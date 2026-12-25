// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust PDF parser and page rasterizer powered by `hayro` (Apache-2.0 OR MIT).
//!
//! Features:
//! - Bounded file reads (`MAX_PDF_FILE_BYTES`) and bounded render dimensions (`MAX_PDF_RENDER_DIM`).
//! - Single-document + bounded 4-page LRU cache so stepping pages in multi-page PDFs
//!   avoids re-reading the file or re-parsing the xref table.
//! - Panic-isolated rasterization against malformed untrusted PDFs.
//! - Embedded standard-14 fonts and CJK CMaps (zero external C/C++ or system-library dependencies).

use crate::bridge::{DecodedImage, rgba_to_bgra_in_place};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf, PdfVersion};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// Hard cap on PDF file bytes loaded into memory (64 MiB).
pub const MAX_PDF_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum rendered PDF page edge length in pixels (fits comfortably inside `2048×2048` atlas).
pub const MAX_PDF_RENDER_DIM: u32 = 1400;
/// Maximum number of rasterized pages retained in memory for the active PDF document.
const MAX_CACHED_PAGES: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PdfCacheKey {
    path: PathBuf,
    size_bytes: u64,
    modified: Option<SystemTime>,
}

struct CachedPdfDoc {
    key: PdfCacheKey,
    pdf: Pdf,
    page_cache: VecDeque<(usize, DecodedImage)>,
}

#[derive(Debug, Clone)]
pub enum PdfRenderOutcome {
    Rendered {
        page: usize,
        total_pages: usize,
        image: DecodedImage,
        version_label: String,
        title: Option<String>,
        author: Option<String>,
    },
    Encrypted,
    InvalidOrUnsupported,
}

/// Thread-safe, bounded PDF renderer with active-document + recent-page caching.
#[derive(Default)]
pub struct PdfRenderer {
    active: Mutex<Option<CachedPdfDoc>>,
}

impl PdfRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads (or reuses cached) `path` and renders `requested_page` (0-indexed, clamped).
    pub fn render_page(
        &self,
        path: &Path,
        size_bytes: u64,
        requested_page: usize,
        max_dim: u32,
    ) -> PdfRenderOutcome {
        if size_bytes == 0 || size_bytes > MAX_PDF_FILE_BYTES {
            return PdfRenderOutcome::InvalidOrUnsupported;
        }
        let modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let key = PdfCacheKey {
            path: path.to_path_buf(),
            size_bytes,
            modified,
        };

        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let needs_load = guard.as_ref().is_none_or(|c| c.key != key);
        if needs_load {
            *guard = None;
            let bytes = match read_bounded_pdf(path, size_bytes) {
                Some(b) => b,
                None => return PdfRenderOutcome::InvalidOrUnsupported,
            };
            match Pdf::new(bytes) {
                Ok(pdf) => {
                    *guard = Some(CachedPdfDoc {
                        key,
                        pdf,
                        page_cache: VecDeque::with_capacity(MAX_CACHED_PAGES),
                    });
                }
                Err(LoadPdfError::Decryption(_)) => return PdfRenderOutcome::Encrypted,
                Err(LoadPdfError::Invalid) => return PdfRenderOutcome::InvalidOrUnsupported,
            }
        }

        let Some(cached) = guard.as_mut() else {
            return PdfRenderOutcome::InvalidOrUnsupported;
        };

        let pages = cached.pdf.pages();
        let total_pages = pages.len();
        if total_pages == 0 {
            return PdfRenderOutcome::InvalidOrUnsupported;
        }
        let page_idx = requested_page.min(total_pages - 1);
        let version_label = format_pdf_version(cached.pdf.version());
        let md = cached.pdf.metadata();
        let title = md.title.as_deref().and_then(decode_pdf_text_string);
        let author = md.author.as_deref().and_then(decode_pdf_text_string);

        // Fast path: return cached rasterized page (MRU promotion).
        if let Some(pos) = cached.page_cache.iter().position(|(idx, _)| *idx == page_idx)
            && let Some((idx, img)) = cached.page_cache.remove(pos)
        {
            let cloned = img.clone();
            cached.page_cache.push_front((idx, img));
            return PdfRenderOutcome::Rendered {
                page: page_idx,
                total_pages,
                image: cloned,
                version_label,
                title,
                author,
            };
        }

        let page = &pages[page_idx];
        let (pw, ph) = page.render_dimensions();
        let Some(scale) = compute_pdf_scale(pw, ph, max_dim) else {
            return PdfRenderOutcome::InvalidOrUnsupported;
        };

        let rendered = catch_unwind(AssertUnwindSafe(|| {
            let render_cache = RenderCache::new();
            let interpreter_settings = InterpreterSettings::default();
            let render_settings = RenderSettings::default();
            let pixmap_settings = PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            };
            let pixmap = render(
                page,
                &render_cache,
                &interpreter_settings,
                &render_settings,
                &pixmap_settings,
            );
            pixmap_to_decoded_image(pixmap)
        }))
        .ok()
        .flatten();

        let Some(image) = rendered else {
            return PdfRenderOutcome::InvalidOrUnsupported;
        };

        if cached.page_cache.len() >= MAX_CACHED_PAGES {
            cached.page_cache.pop_back();
        }
        cached.page_cache.push_front((page_idx, image.clone()));

        PdfRenderOutcome::Rendered {
            page: page_idx,
            total_pages,
            image,
            version_label,
            title,
            author,
        }
    }
}

fn read_bounded_pdf(path: &Path, size_hint: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let cap = (size_hint as usize).min(MAX_PDF_FILE_BYTES as usize);
    let mut raw = Vec::with_capacity(cap);
    file.by_ref()
        .take(MAX_PDF_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.is_empty() || raw.len() as u64 > MAX_PDF_FILE_BYTES {
        return None;
    }
    Some(raw)
}

/// Computes a safe uniform scale factor fitting `(page_w, page_h)` within `max_dim`
/// while guaranteeing non-zero `u16` pixel dimensions matching `hayro::render`'s truncation.
pub fn compute_pdf_scale(page_w: f32, page_h: f32, max_dim: u32) -> Option<f32> {
    if !page_w.is_finite() || !page_h.is_finite() || page_w <= 0.0 || page_h <= 0.0 || max_dim == 0
    {
        return None;
    }
    let clamped_max = max_dim.min(u32::from(u16::MAX)) as f32;
    let max_edge = page_w.max(page_h);
    let mut scale = (clamped_max / max_edge).clamp(0.05, 4.0);
    // Avoid float rounding pushing truncated edge past `max_dim` or `u16::MAX`.
    if (page_w * scale) >= (clamped_max + 1.0) || (page_h * scale) >= (clamped_max + 1.0) {
        scale = (clamped_max / max_edge) * 0.999;
    }
    let out_w = (page_w * scale) as u32;
    let out_h = (page_h * scale) as u32;
    if out_w == 0 || out_h == 0 || out_w > max_dim || out_h > max_dim {
        return None;
    }
    Some(scale)
}

fn pixmap_to_decoded_image(pixmap: hayro::vello_cpu::Pixmap) -> Option<DecodedImage> {
    let width = u32::from(pixmap.width());
    let height = u32::from(pixmap.height());
    if width == 0 || height == 0 {
        return None;
    }
    let mut pixels = pixmap.take_rgba8(ImageAlphaType::Alpha);
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if pixels.len() != expected {
        return None;
    }
    rgba_to_bgra_in_place(&mut pixels);
    Some(DecodedImage {
        width,
        height,
        bgra: pixels,
        translator_name: "hayro".to_string(),
    })
}

fn format_pdf_version(v: PdfVersion) -> String {
    match v {
        PdfVersion::Pdf10 => "PDF 1.0",
        PdfVersion::Pdf11 => "PDF 1.1",
        PdfVersion::Pdf12 => "PDF 1.2",
        PdfVersion::Pdf13 => "PDF 1.3",
        PdfVersion::Pdf14 => "PDF 1.4",
        PdfVersion::Pdf15 => "PDF 1.5",
        PdfVersion::Pdf16 => "PDF 1.6",
        PdfVersion::Pdf17 => "PDF 1.7",
        PdfVersion::Pdf20 => "PDF 2.0",
    }
    .to_string()
}

/// Decodes a PDF info-dictionary string (UTF-16BE BOM or UTF-8/ASCII) cleanly.
pub fn decode_pdf_text_string(bytes: &[u8]) -> Option<String> {
    let decoded = if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_pdf_scale_handles_normal_extreme_and_invalid_dimensions() {
        // US Letter 612 x 792 -> fits inside 1400
        let s = compute_pdf_scale(612.0, 792.0, 1400).expect("letter scale");
        assert!((612.0 * s) as u32 <= 1400);
        assert!((792.0 * s) as u32 <= 1400);
        assert!((792.0 * s) as u32 >= 1398);

        // Small page capped at 4x
        let small = compute_pdf_scale(100.0, 50.0, 1400).expect("small scale");
        assert!((small - 4.0).abs() < 1e-5);

        // Invalid dimensions rejected cleanly
        assert!(compute_pdf_scale(0.0, 100.0, 1400).is_none());
        assert!(compute_pdf_scale(100.0, -5.0, 1400).is_none());
        assert!(compute_pdf_scale(f32::NAN, 100.0, 1400).is_none());
        assert!(compute_pdf_scale(f32::INFINITY, 100.0, 1400).is_none());
        // Extreme 1:2000 aspect ratio where short edge would truncate to 0px -> rejected
        assert!(compute_pdf_scale(1.0, 2000.0, 1400).is_none());
    }

    #[test]
    fn decodes_utf16be_and_utf8_pdf_metadata_strings() {
        // UTF-16BE BOM + "Hi"
        assert_eq!(
            decode_pdf_text_string(&[0xFE, 0xFF, 0x00, b'H', 0x00, b'i']).as_deref(),
            Some("Hi")
        );
        assert_eq!(decode_pdf_text_string(b"  TraceMonkey  ").as_deref(), Some("TraceMonkey"));
        assert_eq!(decode_pdf_text_string(b"   "), None);
    }

    #[test]
    fn pdf_renderer_caches_pages_and_evicts_when_switching_files() {
        let dir = std::env::temp_dir().join("renku_ql_pdf_cache_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_pdf = |r: f32, g: f32, b: f32| -> Vec<u8> {
            let stream = format!("{r} {g} {b} rg 0 0 100 100 re f\n");
            let objs = [
                "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>".to_string(),
                format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
            ];
            let mut out = b"%PDF-1.4\n".to_vec();
            let mut offs = Vec::new();
            for (i, o) in objs.iter().enumerate() {
                offs.push(out.len());
                out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
            }
            let xref = out.len();
            out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
            for off in offs {
                out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
            }
            out.extend_from_slice(
                format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes(),
            );
            out
        };

        let p1 = dir.join("green.pdf");
        let p2 = dir.join("yellow.pdf");
        let b1 = make_pdf(0.0, 1.0, 0.0);
        let b2 = make_pdf(1.0, 1.0, 0.0);
        std::fs::write(&p1, &b1).unwrap();
        std::fs::write(&p2, &b2).unwrap();

        let renderer = PdfRenderer::new();
        let first = renderer.render_page(&p1, b1.len() as u64, 0, 200);
        let second = renderer.render_page(&p1, b1.len() as u64, 0, 200);
        match (first, second) {
            (
                PdfRenderOutcome::Rendered { image: a, .. },
                PdfRenderOutcome::Rendered { image: b, .. },
            ) => assert_eq!(a, b, "cached page must match freshly rendered page"),
            other => panic!("expected rendered outcomes, got {other:?}"),
        }

        // Switching to p2 replaces cache and renders yellow (R>220, G>220, B<20 in BGRA)
        match renderer.render_page(&p2, b2.len() as u64, 0, 200) {
            PdfRenderOutcome::Rendered { image, .. } => {
                let mid = ((image.height / 2) * image.width + (image.width / 2)) as usize * 4;
                assert!(image.bgra[mid] < 20 && image.bgra[mid + 1] > 220 && image.bgra[mid + 2] > 220);
            }
            other => panic!("expected rendered p2, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
