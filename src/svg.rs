// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust bounded SVG / SVGZ vector graphics rasterizer powered by `resvg`.

use crate::bridge::{DecodedImage, read_regular_file_bounded};
use flate2::read::GzDecoder;
use image::{ImageReader, Limits};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{FontdbResolver, ImageHrefResolver, Options, Resolvers, Tree, fontdb};
use std::io::{Cursor, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const MAX_SVG_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_SVG_DATA_URI_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SVG_RENDER_DIM: u32 = 1400;
const MAX_SVG_DATA_IMAGES: usize = 16;
const MAX_SVG_DATA_IMAGE_DIM: u32 = 4096;
const MAX_SVG_DATA_IMAGE_PIXELS: u64 = 8_000_000;
const MAX_SVG_DATA_IMAGE_ALLOC_BYTES: u64 = 32 * 1024 * 1024;

fn pick_installed_family(db: &fontdb::Database, preferred: &[&str]) -> Option<String> {
    for &want in preferred {
        if db
            .faces()
            .any(|face| face.families.iter().any(|(name, _)| name == want))
        {
            return Some(want.to_string());
        }
    }
    db.faces()
        .find_map(|face| face.families.first().map(|(name, _)| name.clone()))
}

fn shared_svg_font_resolver() -> &'static FontdbResolver {
    static RESOLVER: OnceLock<FontdbResolver> = OnceLock::new();
    RESOLVER.get_or_init(|| {
        FontdbResolver::new(|| {
            let mut db = fontdb::Database::new();
            let user_fonts = renku_kit::user_home_dir("/boot/home")
                .join("config/non-packaged/data/fonts");
            for dir in [
                PathBuf::from("/boot/system/data/fonts/ttfonts"),
                user_fonts,
                PathBuf::from("/usr/share/fonts/truetype/noto"),
                PathBuf::from("/usr/share/fonts/truetype/dejavu"),
            ] {
                if dir.is_dir() {
                    db.load_fonts_dir(&dir);
                }
            }
            if let Some(sans) =
                pick_installed_family(&db, &["Noto Sans", "DejaVu Sans", "Liberation Sans"])
            {
                db.set_sans_serif_family(sans.clone());
                db.set_cursive_family(sans.clone());
                db.set_fantasy_family(sans.clone());
                let serif =
                    pick_installed_family(&db, &["Noto Serif", "DejaVu Serif", "Liberation Serif"])
                        .unwrap_or_else(|| sans.clone());
                db.set_serif_family(serif);
                let mono = pick_installed_family(
                    &db,
                    &["Noto Sans Mono", "DejaVu Sans Mono", "Liberation Mono"],
                )
                .unwrap_or(sans);
                db.set_monospace_family(mono);
            }
            db
        })
    })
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

/// Bounded gzip decompression for `.svgz` payloads: stops strictly at
/// `MAX_SVG_FILE_BYTES + 1` so crafted gzip bombs cannot cause OOM.
fn decompress_svg_if_gzipped(data: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
    if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
        let mut out = Vec::new();
        GzDecoder::new(data)
            .take(MAX_SVG_FILE_BYTES + 1)
            .read_to_end(&mut out)
            .ok()?;
        if out.is_empty() || (out.len() as u64) > MAX_SVG_FILE_BYTES {
            return None;
        }
        Some(std::borrow::Cow::Owned(out))
    } else {
        Some(std::borrow::Cow::Borrowed(data))
    }
}

/// Validates an embedded SVG `data:` image payload before forwarding to `resvg`:
/// rejects nested SVGs (`image/svg+xml`, `text/plain`) and pre-validates raster
/// dimensions via `image::ImageReader::into_dimensions` to block decompression bombs
/// (e.g. tiny 65535×65535 GIF/PNG payloads).
fn is_safe_svg_data_image(mime: &str, raw: &[u8]) -> bool {
    if raw.is_empty() || raw.len() > MAX_SVG_DATA_URI_BYTES {
        return false;
    }
    let mime_base = mime.split(';').next().unwrap_or("").trim();
    if mime_base.eq_ignore_ascii_case("image/svg+xml")
        || mime_base.eq_ignore_ascii_case("text/plain")
        || mime_base.to_ascii_lowercase().contains("svg")
    {
        return false;
    }
    let mut reader = match ImageReader::new(Cursor::new(raw)).with_guessed_format() {
        Ok(r) => r,
        Err(_) => return false,
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SVG_DATA_IMAGE_DIM);
    limits.max_image_height = Some(MAX_SVG_DATA_IMAGE_DIM);
    limits.max_alloc = Some(MAX_SVG_DATA_IMAGE_ALLOC_BYTES);
    reader.limits(limits);
    let Ok((w, h)) = reader.into_dimensions() else {
        return false;
    };
    w > 0
        && h > 0
        && w <= MAX_SVG_DATA_IMAGE_DIM
        && h <= MAX_SVG_DATA_IMAGE_DIM
        && u64::from(w).saturating_mul(u64::from(h)) <= MAX_SVG_DATA_IMAGE_PIXELS
}

/// Rasterizes raw SVG or gzip-compressed SVGZ bytes into straight BGRA8.
/// Disables external/filesystem `<image href="...">` resolution and bounds
/// both `data:` URIs (nested SVGs, image count, decoded dimensions) and `.svgz`
/// gunzip expansion.
pub fn render_svg_bytes(data: &[u8], max_dim: u32) -> Option<(DecodedImage, (u32, u32))> {
    if data.is_empty() || data.len() as u64 > MAX_SVG_FILE_BYTES || max_dim == 0 {
        return None;
    }
    let xml_bytes = decompress_svg_if_gzipped(data)?;
    let xml_str = std::str::from_utf8(&xml_bytes).ok()?;
    let clamped_max = max_dim.clamp(64, MAX_SVG_RENDER_DIM);
    catch_unwind(AssertUnwindSafe(|| {
        let default_data = ImageHrefResolver::default_data_resolver();
        let embedded_count = AtomicUsize::new(0);
        let opts = Options {
            resources_dir: None,
            font_family: "sans-serif".to_string(),
            max_depth: 256,
            ..Default::default()
        };
        let resolvers = Resolvers {
            image_href: ImageHrefResolver {
                resolve_data: Box::new(move |mime, raw, opts, resolvers| {
                    if embedded_count.fetch_add(1, Ordering::Relaxed) >= MAX_SVG_DATA_IMAGES {
                        return None;
                    }
                    if !is_safe_svg_data_image(mime, &raw) {
                        return None;
                    }
                    default_data(mime, raw, opts, resolvers)
                }),
                // Never read arbitrary local files, FIFOs, or `/dev/zero` via SVG hrefs.
                resolve_string: Box::new(|_, _, _| None),
            },
            font: shared_svg_font_resolver(),
        };
        let tree = Tree::from_str(xml_str, &opts, &resolvers).ok()?;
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
    let buf = read_regular_file_bounded(path, MAX_SVG_FILE_BYTES)?;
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

    #[test]
    fn blocks_svg_local_file_href_and_bounds_svgz_decompression_bombs() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // 1. Local file <image href="..."> must NEVER be read from disk (CRIT-01).
        let dir = std::env::temp_dir().join(format!("renku_ql_svg_sec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secret_png = dir.join("secret.png");
        let red_img = image::RgbaImage::from_pixel(16, 16, image::Rgba([255, 0, 0, 255]));
        red_img.save(&secret_png).unwrap();

        let lfi_svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
                <rect x="0" y="0" width="64" height="64" fill="#00ff00"/>
                <image href="{}" x="0" y="0" width="64" height="64"/>
            </svg>"##,
            secret_png.display()
        );
        let (img, _) = render_svg_bytes(lfi_svg.as_bytes(), 64).expect("svg renders backdrop");
        // Center pixel must stay pure green (#00ff00 -> BGRA [0, 255, 0, 255]), NOT red from secret.png!
        let mid = (32 * 64 + 32) * 4;
        assert!(img.bgra[mid + 1] > 200 && img.bgra[mid + 2] < 20);

        // 2. Valid small .svgz renders cleanly.
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#102030"/></svg>"##,
        )
        .unwrap();
        let valid_svgz = gz.finish().unwrap();
        assert!(render_svg_bytes(&valid_svgz, 64).is_some());

        // 3. Oversized .svgz bomb (> MAX_SVG_FILE_BYTES uncompressed) is rejected cleanly.
        let mut bomb_gz = GzEncoder::new(Vec::new(), Compression::best());
        let chunk = vec![b' '; 64 * 1024];
        for _ in 0..((MAX_SVG_FILE_BYTES / (64 * 1024)) + 2) {
            bomb_gz.write_all(&chunk).unwrap();
        }
        let bomb_svgz = bomb_gz.finish().unwrap();
        assert!((bomb_svgz.len() as u64) < MAX_SVG_FILE_BYTES);
        assert!(render_svg_bytes(&bomb_svgz, 64).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renders_svg_text_elements_using_installed_system_fonts() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="320" height="120" viewBox="0 0 320 120">
            <rect width="320" height="120" fill="#000000"/>
            <text x="160" y="76" text-anchor="middle" fill="#ffffff" font-size="40">RenkuOS</text>
        </svg>"##;
        let (img, _) = render_svg_bytes(svg, 320).expect("SVG with text must rasterize");
        let bright_pixels = img
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 180 && px[1] > 180 && px[2] > 180)
            .count();
        assert!(
            bright_pixels > 100,
            "expected visible rasterized SVG <text> ink pixels, got {bright_pixels}"
        );
    }

    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
            let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn blocks_svg_data_uri_decompression_bombs_and_nested_svg_images() {
        // 1. Crafted 65535x65535 GIF89a header (~42 bytes) embedded as data:image/gif
        // must be rejected BEFORE resvg attempts a >16 GiB allocation (QL-C1).
        let mut gif_bomb: Vec<u8> = Vec::new();
        gif_bomb.extend_from_slice(b"GIF89a");
        gif_bomb.extend_from_slice(&65535u16.to_le_bytes()); // logical width
        gif_bomb.extend_from_slice(&65535u16.to_le_bytes()); // logical height
        gif_bomb.extend_from_slice(&[0x80, 0x00, 0x00]); // GCT flag (2 colors)
        gif_bomb.extend_from_slice(&[0xff, 0x00, 0x00, 0x00, 0x00, 0x00]); // red, black
        gif_bomb.push(0x2c); // image descriptor
        gif_bomb.extend_from_slice(&[0, 0, 0, 0]);
        gif_bomb.extend_from_slice(&65535u16.to_le_bytes());
        gif_bomb.extend_from_slice(&65535u16.to_le_bytes());
        gif_bomb.extend_from_slice(&[0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b]);
        assert!(!is_safe_svg_data_image("image/gif", &gif_bomb));

        let bomb_svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
                <rect x="0" y="0" width="64" height="64" fill="#00ff00"/>
                <image href="data:image/gif;base64,{}" x="0" y="0" width="64" height="64"/>
            </svg>"##,
            encode_base64(&gif_bomb)
        );
        let (img, _) = render_svg_bytes(bomb_svg.as_bytes(), 64).expect("backdrop must render");
        let mid = (32 * 64 + 32) * 4;
        assert!(img.bgra[mid + 1] > 200 && img.bgra[mid + 2] < 20);

        // 2. Nested data:image/svg+xml and text/plain data URIs must be blocked.
        let nested_inner = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#ff0000"/></svg>"##;
        assert!(!is_safe_svg_data_image("image/svg+xml", nested_inner));
        assert!(!is_safe_svg_data_image("text/plain", nested_inner));
        let nested_svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
                <rect x="0" y="0" width="64" height="64" fill="#00ff00"/>
                <image href="data:image/svg+xml;base64,{}" x="0" y="0" width="64" height="64"/>
            </svg>"##,
            encode_base64(nested_inner)
        );
        let (img2, _) = render_svg_bytes(nested_svg.as_bytes(), 64).expect("backdrop must render");
        assert!(img2.bgra[mid + 1] > 200 && img2.bgra[mid + 2] < 20);

        // 3. Valid small data:image/png still renders properly.
        let red_png_img = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(red_png_img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        assert!(is_safe_svg_data_image("image/png", &png_bytes));
        let valid_svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
                <rect x="0" y="0" width="64" height="64" fill="#00ff00"/>
                <image href="data:image/png;base64,{}" x="0" y="0" width="64" height="64"/>
            </svg>"##,
            encode_base64(&png_bytes)
        );
        let (img3, _) = render_svg_bytes(valid_svg.as_bytes(), 64).expect("valid embedded png");
        assert!(img3.bgra[mid + 2] > 200 && img3.bgra[mid + 1] < 20);
    }
}
