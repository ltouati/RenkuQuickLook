// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust bounded SVG / SVGZ vector graphics rasterizer powered by `resvg`.

use crate::bridge::DecodedImage;
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree, fontdb};
use std::fs::File;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, OnceLock};

pub const MAX_SVG_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_SVG_RENDER_DIM: u32 = 1400;

fn shared_svg_fontdb() -> Arc<fontdb::Database> {
    static DB: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    Arc::clone(DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        for dir in [
            "/boot/system/data/fonts/ttfonts",
            "/boot/home/config/non-packaged/data/fonts",
            "/usr/share/fonts/truetype/noto",
            "/usr/share/fonts/truetype/dejavu",
        ] {
            if Path::new(dir).is_dir() {
                db.load_fonts_dir(dir);
            }
        }
        Arc::new(db)
    }))
}

/// Converts `tiny_skia` premultiplied RGBA8 pixels into straight BGRA8 for GPUI.
fn premul_rgba_to_straight_bgra(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    for px in src.as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        } else {
            let a16 = u16::from(a);
            let r = ((u16::from(px[0]) * 255 + (a16 / 2)) / a16).min(255) as u8;
            let g = ((u16::from(px[1]) * 255 + (a16 / 2)) / a16).min(255) as u8;
            let b = ((u16::from(px[2]) * 255 + (a16 / 2)) / a16).min(255) as u8;
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    out
}

/// Rasterizes raw SVG or gzip-compressed SVGZ bytes into straight BGRA8.
pub fn render_svg_bytes(data: &[u8], max_dim: u32) -> Option<(DecodedImage, (u32, u32))> {
    if data.is_empty() || data.len() as u64 > MAX_SVG_FILE_BYTES || max_dim == 0 {
        return None;
    }
    let clamped_max = max_dim.clamp(64, MAX_SVG_RENDER_DIM);
    catch_unwind(AssertUnwindSafe(|| {
        let opts = Options {
            fontdb: shared_svg_fontdb(),
            ..Default::default()
        };
        let tree = Tree::from_data(data, &opts).ok()?;
        let sz = tree.size();
        let orig_w = sz.width();
        let orig_h = sz.height();
        if !orig_w.is_finite() || !orig_h.is_finite() || orig_w <= 0.0 || orig_h <= 0.0 {
            return None;
        }
        let max_orig = orig_w.max(orig_h);
        let scale = (clamped_max as f32 / max_orig).clamp(0.01, 16.0);
        let target_w = ((orig_w * scale).round() as u32).clamp(1, clamped_max);
        let target_h = ((orig_h * scale).round() as u32).clamp(1, clamped_max);
        let mut pixmap = Pixmap::new(target_w, target_h)?;
        let sx = target_w as f32 / orig_w;
        let sy = target_h as f32 / orig_h;
        resvg::render(&tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());

        let bgra = premul_rgba_to_straight_bgra(pixmap.data());
        Some((
            DecodedImage {
                width: target_w,
                height: target_h,
                bgra,
                translator_name: "SVG".to_string(),
            },
            (orig_w.round().max(1.0) as u32, orig_h.round().max(1.0) as u32),
        ))
    }))
    .ok()
    .flatten()
}

pub fn render_svg_file(
    path: &Path,
    size_bytes: u64,
    max_dim: u32,
) -> Option<(DecodedImage, (u32, u32))> {
    if size_bytes == 0 || size_bytes > MAX_SVG_FILE_BYTES {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(size_bytes as usize);
    file.by_ref()
        .take(MAX_SVG_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_SVG_FILE_BYTES {
        return None;
    }
    render_svg_bytes(&buf, max_dim)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_valid_svg_to_straight_bgra_and_rejects_malformed() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
            <rect x="0" y="0" width="200" height="100" fill="#e03020"/>
            <circle cx="100" cy="50" r="30" fill="#2060e0"/>
        </svg>"##;
        let (img, orig) = render_svg_bytes(svg, 400).expect("valid SVG must rasterize");
        assert_eq!(orig, (200, 100));
        assert_eq!(img.width, 400);
        assert_eq!(img.height, 200);
        // Corner pixel is red (#e03020) in BGRA -> B=0x20, G=0x30, R=0xe0, A=0xff
        let c = (4 * img.width + 4) as usize * 4;
        assert!(img.bgra[c + 2] > 200 && img.bgra[c] < 50 && img.bgra[c + 3] == 255);
        // Center pixel is blue (#2060e0) in BGRA -> B=0xe0, G=0x60, R=0x20, A=0xff
        let mid = ((img.height / 2) * img.width + (img.width / 2)) as usize * 4;
        assert!(img.bgra[mid] > 200 && img.bgra[mid + 2] < 50 && img.bgra[mid + 3] == 255);

        assert!(render_svg_bytes(b"not an svg <broken", 400).is_none());
    }
}
