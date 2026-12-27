// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust TrueType / OpenType (`.ttf` / `.otf`) font metadata inspector
//! and multi-size typographic specimen rasterizer powered by `ttf-parser` & `fontdue`.

use crate::bridge::{DecodedImage, read_regular_file_bounded};
use fontdue::{Font, FontSettings};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use ttf_parser::{Face, name_id};

pub const MAX_FONT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FONT_NAME_CHARS: usize = 256;
const MAX_SPECIMEN_DRAW_CHARS: usize = 256;
/// Reject malformed `unitsPerEm` below OpenType's minimum (16) to avoid extreme
/// glyph scaling factors that trigger OOM/i32-wrap in `fontdue::rasterize`.
const MIN_FONT_UNITS_PER_EM: u16 = 16;
/// Hard per-glyph raster bounds checked via `font.metrics()` BEFORE calling
/// `font.rasterize()` (which allocates `w * h + 3` floats without a cap).
const MAX_GLYPH_RASTER_DIM: usize = 512;
const MAX_GLYPH_RASTER_PIXELS: usize = 65_536;
pub const SPECIMEN_WIDTH: u32 = 960;
pub const SPECIMEN_HEIGHT: u32 = 620;

#[inline]
fn is_safe_glyph_raster_bounds(width: usize, height: usize) -> bool {
    width <= MAX_GLYPH_RASTER_DIM
        && height <= MAX_GLYPH_RASTER_DIM
        && width
            .checked_mul(height)
            .is_some_and(|pixels| pixels <= MAX_GLYPH_RASTER_PIXELS)
}

#[derive(Debug, Clone)]
pub struct FontSpecimen {
    pub family: String,
    pub style: String,
    pub glyph_count: u16,
    pub details: Vec<(String, String)>,
    pub image: DecodedImage,
}

fn find_name(face: &Face<'_>, id: u16) -> Option<String> {
    face.names()
        .into_iter()
        .take(512)
        .filter(|n| n.name_id == id)
        .find_map(|n| {
            let s = n.to_string()?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.chars().take(MAX_FONT_NAME_CHARS).collect())
            }
        })
}

fn rgb_to_bgra(hex: u32) -> [u8; 4] {
    [
        (hex & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        ((hex >> 16) & 0xff) as u8,
        255,
    ]
}

struct SpecimenCanvas {
    bgra: Vec<u8>,
    width: usize,
    height: usize,
}

impl SpecimenCanvas {
    fn new(width: usize, height: usize, bg: [u8; 4]) -> Self {
        let mut bgra = Vec::with_capacity(width * height * 4);
        for _ in 0..(width * height) {
            bgra.extend_from_slice(&bg);
        }
        Self { bgra, width, height }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, fg: [u8; 4], alpha: u8) {
        if alpha == 0 || x < 0 || y < 0 || x as usize >= self.width || y as usize >= self.height {
            return;
        }
        let idx = (y as usize * self.width + x as usize) * 4;
        let a = u16::from(alpha);
        let inv = 255 - a;
        for c in 0..3 {
            self.bgra[idx + c] =
                ((u16::from(fg[c]) * a + u16::from(self.bgra[idx + c]) * inv + 127) / 255) as u8;
        }
        self.bgra[idx + 3] = 255;
    }

    fn draw_text(
        &mut self,
        font: &Font,
        text: &str,
        size_px: f32,
        origin: (f32, f32),
        max_x: f32,
        fg: [u8; 4],
    ) {
        let (start_x, baseline_y) = origin;
        let mut pen_x = start_x;
        for ch in text.chars().take(MAX_SPECIMEN_DRAW_CHARS) {
            // Query cheap outline bounds BEFORE calling `font.rasterize`, which
            // allocates `vec![0.0f32; w * h + 3]` with no internal cap (QL-C2).
            let pre = font.metrics(ch, size_px);
            if !pre.advance_width.is_finite() || pre.advance_width < 0.0 {
                continue;
            }
            if pen_x + pre.advance_width > max_x && pen_x > start_x {
                break;
            }
            if !is_safe_glyph_raster_bounds(pre.width, pre.height) {
                pen_x += pre.advance_width;
                continue;
            }
            let (metrics, bitmap) = font.rasterize(ch, size_px);
            if !metrics.advance_width.is_finite() || metrics.advance_width < 0.0 {
                continue;
            }
            if !is_safe_glyph_raster_bounds(metrics.width, metrics.height) {
                pen_x += metrics.advance_width;
                continue;
            }
            let gx0 = (pen_x + metrics.xmin as f32).round().clamp(-10_000.0, 10_000.0) as i32;
            let gy0 = (baseline_y - metrics.ymin as f32 - metrics.height as f32)
                .round()
                .clamp(-10_000.0, 10_000.0) as i32;
            if metrics.width.checked_mul(metrics.height) != Some(bitmap.len()) {
                pen_x += metrics.advance_width;
                continue;
            }
            for row in 0..metrics.height {
                let Some(py) = gy0.checked_add(i32::try_from(row).unwrap_or(i32::MAX)) else {
                    continue;
                };
                for col in 0..metrics.width {
                    let Some(px) = gx0.checked_add(i32::try_from(col).unwrap_or(i32::MAX)) else {
                        continue;
                    };
                    let cov = bitmap[row * metrics.width + col];
                    self.blend_pixel(px, py, fg, cov);
                }
            }
            pen_x += metrics.advance_width;
        }
    }

    fn draw_hline(&mut self, x0: usize, x1: usize, y: usize, color: [u8; 4]) {
        if y >= self.height {
            return;
        }
        let end = x1.min(self.width);
        for x in x0.min(end)..end {
            let idx = (y * self.width + x) * 4;
            self.bgra[idx..idx + 4].copy_from_slice(&color);
        }
    }
}

/// Parses `.ttf` / `.otf` metadata and rasterizes a crisp multi-size specimen sheet.
pub fn render_font_bytes(data: &[u8], dark_mode: bool) -> Option<FontSpecimen> {
    if data.is_empty() || data.len() as u64 > MAX_FONT_FILE_BYTES {
        return None;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let face = Face::parse(data, 0).ok()?;
        if face.units_per_em() < MIN_FONT_UNITS_PER_EM {
            return None;
        }
        let family = find_name(&face, name_id::TYPOGRAPHIC_FAMILY)
            .or_else(|| find_name(&face, name_id::FAMILY))
            .unwrap_or_else(|| "Font".to_string());
        let style = find_name(&face, name_id::TYPOGRAPHIC_SUBFAMILY)
            .or_else(|| find_name(&face, name_id::SUBFAMILY))
            .unwrap_or_else(|| "Regular".to_string());
        let glyph_count = face.number_of_glyphs();
        let weight = face.weight().to_number();
        let is_mono = face.is_monospaced();
        let is_italic = face.is_italic();
        let version = find_name(&face, name_id::VERSION);

        let font = Font::from_bytes(data, FontSettings::default()).ok()?;
        let w = SPECIMEN_WIDTH as usize;
        let h = SPECIMEN_HEIGHT as usize;
        let bg = rgb_to_bgra(if dark_mode { 0x1e2024 } else { 0xffffff });
        let fg = rgb_to_bgra(if dark_mode { 0xf0f2f5 } else { 0x141414 });
        let muted = rgb_to_bgra(if dark_mode { 0x9aa2b0 } else { 0x626870 });
        let rule = rgb_to_bgra(if dark_mode { 0x383c44 } else { 0xd8dce2 });

        let mut canvas = SpecimenCanvas::new(w, h, bg);

        let pad = 40.0;
        let max_x = (w as f32) - pad;
        let title = if style.eq_ignore_ascii_case("Regular") {
            family.clone()
        } else {
            format!("{family} {style}")
        };
        canvas.draw_text(&font, &title, 42.0, (pad, 76.0), max_x, fg);

        let meta_line = format!(
            "{style}  ·  Weight {weight}{}  ·  {glyph_count} glyphs",
            if is_mono {
                "  ·  Monospace"
            } else if is_italic {
                "  ·  Italic"
            } else {
                ""
            }
        );
        canvas.draw_text(&font, &meta_line, 16.0, (pad, 108.0), max_x, muted);
        canvas.draw_hline(pad as usize, w - pad as usize, 126, rule);

        // Character set showcase
        canvas.draw_text(&font, "ABCDEFGHIJKLMNOPQRSTUVWXYZ", 24.0, (pad, 174.0), max_x, fg);
        canvas.draw_text(&font, "abcdefghijklmnopqrstuvwxyz", 24.0, (pad, 212.0), max_x, fg);
        canvas.draw_text(
            &font,
            "0123456789   !@#$%&*()+-=[]{};:'\",.<>?/",
            22.0,
            (pad, 250.0),
            max_x,
            muted,
        );
        canvas.draw_hline(pad as usize, w - pad as usize, 274, rule);

        // Multi-size typographic waterfall (sizes tuned so even heavy display faces
        // render the complete pangram with comfortable right margin).
        const PANGRAM: &str = "The quick brown fox jumps over the lazy dog.";
        let waterfall = [
            (14.0, 316.0),
            (18.0, 356.0),
            (22.0, 402.0),
            (28.0, 456.0),
            (34.0, 520.0),
        ];
        for (sz, y) in waterfall {
            let tag = format!("{:.0}", sz);
            canvas.draw_text(&font, &tag, 13.0, (pad, y), pad + 34.0, muted);
            canvas.draw_text(&font, PANGRAM, sz, (pad + 42.0, y), max_x, fg);
        }

        let mut details = vec![
            ("Family".to_string(), family.clone()),
            ("Style".to_string(), style.clone()),
            ("Weight".to_string(), weight.to_string()),
            ("Glyphs".to_string(), glyph_count.to_string()),
        ];
        if let Some(v) = version {
            details.push(("Version".to_string(), v));
        }

        Some(FontSpecimen {
            family,
            style,
            glyph_count,
            details,
            image: DecodedImage {
                width: SPECIMEN_WIDTH,
                height: SPECIMEN_HEIGHT,
                bgra: canvas.bgra,
                translator_name: "Font Specimen".to_string(),
            },
        })
    }))
    .ok()
    .flatten()
}

pub fn render_font_file(path: &Path, size_bytes: u64, dark_mode: bool) -> Option<FontSpecimen> {
    if size_bytes == 0 || size_bytes > MAX_FONT_FILE_BYTES {
        return None;
    }
    let buf = read_regular_file_bounded(path, MAX_FONT_FILE_BYTES)?;
    render_font_bytes(&buf, dark_mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_system_ttf() -> Option<std::path::PathBuf> {
        for candidate in [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        ] {
            let p = Path::new(candidate);
            if p.exists() {
                return Some(p.to_path_buf());
            }
        }
        fn walk(dir: &Path, depth: u32) -> Option<std::path::PathBuf> {
            if depth == 0 {
                return None;
            }
            for entry in std::fs::read_dir(dir).ok()?.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if let Some(found) = walk(&p, depth - 1) {
                        return Some(found);
                    }
                } else if p
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("ttf"))
                {
                    return Some(p);
                }
            }
            None
        }
        walk(Path::new("/usr/share/fonts"), 4)
    }

    #[test]
    fn renders_real_ttf_specimen_with_metadata_and_visible_glyph_ink() {
        let Some(font_path) = find_system_ttf() else {
            return;
        };
        let bytes = std::fs::read(&font_path).unwrap();
        let spec = render_font_bytes(&bytes, false).expect("valid TTF must render specimen");
        assert!(!spec.family.is_empty());
        assert!(spec.glyph_count > 10);
        assert_eq!(spec.image.width, SPECIMEN_WIDTH);
        assert_eq!(spec.image.height, SPECIMEN_HEIGHT);

        let mut dark_pixels = 0usize;
        for px in spec.image.bgra.as_chunks::<4>().0 {
            if px[0] < 100 && px[1] < 100 && px[2] < 100 {
                dark_pixels += 1;
            }
        }
        assert!(
            dark_pixels > 500,
            "specimen must draw visible glyph ink, got {dark_pixels}"
        );

        assert!(render_font_bytes(b"not a valid font file", false).is_none());
    }

    #[test]
    fn rejects_tiny_units_per_em_and_oversized_glyph_metrics() {
        assert!(is_safe_glyph_raster_bounds(64, 64));
        assert!(!is_safe_glyph_raster_bounds(MAX_GLYPH_RASTER_DIM + 1, 16));
        assert!(!is_safe_glyph_raster_bounds(16, MAX_GLYPH_RASTER_DIM + 1));
        assert!(!is_safe_glyph_raster_bounds(300, 300)); // 90_000 > 65_536
        assert!(!is_safe_glyph_raster_bounds(usize::MAX, 2));

        // Patch a real TTF's `head` table `unitsPerEm` to 1 (< 16) and assert rejection.
        let Some(font_path) = find_system_ttf() else {
            return;
        };
        let mut crafted = std::fs::read(&font_path).unwrap();
        if crafted.len() > 12 {
            let num_tables = u16::from_be_bytes([crafted[4], crafted[5]]) as usize;
            for t in 0..num_tables {
                let rec = 12 + t * 16;
                if rec + 16 <= crafted.len() && &crafted[rec..rec + 4] == b"head" {
                    let offset = u32::from_be_bytes([
                        crafted[rec + 8],
                        crafted[rec + 9],
                        crafted[rec + 10],
                        crafted[rec + 11],
                    ]) as usize;
                    if offset + 20 <= crafted.len() {
                        // unitsPerEm lives at head+18 (u16 BE)
                        crafted[offset + 18] = 0;
                        crafted[offset + 19] = 1;
                        assert!(
                            render_font_bytes(&crafted, false).is_none(),
                            "font with unitsPerEm < 16 must be rejected before rasterization"
                        );
                    }
                    break;
                }
            }
        }
    }
}
