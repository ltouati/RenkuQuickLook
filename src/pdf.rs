// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust PDF parser and page rasterizer powered by `hayro` (Apache-2.0 OR MIT).
//!
//! Features:
//! - Bounded file reads (`MAX_PDF_FILE_BYTES`) and bounded render dimensions (`MAX_PDF_RENDER_DIM`).
//! - Multi-document + byte-bounded multi-page LRU cache (`Arc<DecodedImage>`) keyed by
//!   `(path, size, mtime, page_idx, max_dim)` so stepping pages or switching away and back
//!   never re-parses the PDF or re-rasterizes cached pages.
//! - Panic-isolated rasterization against malformed untrusted PDFs.
//! - Embedded standard-14 fonts and CJK CMaps (zero external C/C++ or system-library dependencies).

use crate::bridge::{DecodedImage, read_regular_file_bounded, rgba_to_bgra_in_place};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf, PdfVersion};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Hard cap on PDF file bytes loaded into memory (64 MiB).
pub const MAX_PDF_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum rendered PDF page edge length in pixels (fits comfortably inside `2048×2048` atlas).
pub const MAX_PDF_RENDER_DIM: u32 = 1400;
/// Maximum parsed PDF documents retained in memory simultaneously.
const MAX_CACHED_DOCS: usize = 4;
/// Maximum total raw PDF document bytes retained across cached `Pdf` instances (96 MiB).
const MAX_CACHED_DOC_BYTES: usize = 96 * 1024 * 1024;
/// Maximum byte length decoded from PDF Info metadata fields (Title / Author).
const MAX_PDF_META_BYTES: usize = 1024;
/// Maximum rasterized PDF pages retained across cached documents.
const MAX_CACHED_PAGES: usize = 16;
/// Maximum total rasterized BGRA bytes retained across all cached PDF pages (64 MiB).
const MAX_PDF_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PdfCacheKey {
    path: PathBuf,
    size_bytes: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PdfPageKey {
    doc: PdfCacheKey,
    page_idx: usize,
    max_dim: u32,
}

struct CachedPdfDoc {
    key: PdfCacheKey,
    pdf: Pdf,
    raw_bytes: usize,
    total_pages: usize,
    version_label: String,
    title: Option<String>,
    author: Option<String>,
}

struct CachedPdfPage {
    key: PdfPageKey,
    image: Arc<DecodedImage>,
    bytes: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PdfCacheStats {
    pub doc_loads: u64,
    pub page_renders: u64,
    pub page_hits: u64,
    pub cached_bytes: usize,
}

struct PdfCacheState {
    max_docs: usize,
    max_pages: usize,
    max_bytes: usize,
    cached_doc_bytes: usize,
    docs: VecDeque<CachedPdfDoc>,
    pages: VecDeque<CachedPdfPage>,
    stats: PdfCacheStats,
}

impl PdfCacheState {
    fn new(max_docs: usize, max_pages: usize, max_bytes: usize) -> Self {
        Self {
            max_docs: max_docs.max(1),
            max_pages: max_pages.max(1),
            max_bytes,
            cached_doc_bytes: 0,
            docs: VecDeque::with_capacity(max_docs.max(1)),
            pages: VecDeque::with_capacity(max_pages.max(1)),
            stats: PdfCacheStats::default(),
        }
    }

    fn get_or_load_doc(
        &mut self,
        path: &Path,
        size_bytes: u64,
        key: &PdfCacheKey,
    ) -> Result<&CachedPdfDoc, PdfRenderOutcome> {
        if let Some(pos) = self.docs.iter().position(|c| &c.key == key) {
            if pos > 0
                && let Some(doc) = self.docs.remove(pos)
            {
                self.docs.push_front(doc);
            }
            return self
                .docs
                .front()
                .ok_or(PdfRenderOutcome::InvalidOrUnsupported);
        }

        let Some(bytes) = read_bounded_pdf(path, size_bytes) else {
            return Err(PdfRenderOutcome::InvalidOrUnsupported);
        };
        let raw_bytes = bytes.len();
        let parsed = catch_unwind(AssertUnwindSafe(move || match Pdf::new(bytes) {
            Ok(pdf) => {
                let total_pages = pdf.pages().len();
                let version_label = format_pdf_version(pdf.version());
                let md = pdf.metadata();
                let title = md.title.as_deref().and_then(decode_pdf_text_string);
                let author = md.author.as_deref().and_then(decode_pdf_text_string);
                Ok((pdf, total_pages, version_label, title, author))
            }
            Err(LoadPdfError::Decryption(_)) => Err(PdfRenderOutcome::Encrypted),
            Err(LoadPdfError::Invalid) => Err(PdfRenderOutcome::InvalidOrUnsupported),
        }))
        .unwrap_or(Err(PdfRenderOutcome::InvalidOrUnsupported))?;

        let (pdf, total_pages, version_label, title, author) = parsed;

        // Invalidate any stale cached pages from an older version of the same path.
        self.invalidate_stale_path(&key.path, key);

        while !self.docs.is_empty()
            && (self.docs.len() >= self.max_docs
                || self.cached_doc_bytes.saturating_add(raw_bytes) > MAX_CACHED_DOC_BYTES)
        {
            if let Some(evicted) = self.docs.pop_back() {
                self.cached_doc_bytes = self.cached_doc_bytes.saturating_sub(evicted.raw_bytes);
            }
        }
        self.cached_doc_bytes = self.cached_doc_bytes.saturating_add(raw_bytes);
        self.docs.push_front(CachedPdfDoc {
            key: key.clone(),
            pdf,
            raw_bytes,
            total_pages,
            version_label,
            title,
            author,
        });
        self.stats.doc_loads += 1;
        self.docs
            .front()
            .ok_or(PdfRenderOutcome::InvalidOrUnsupported)
    }

    fn invalidate_stale_path(&mut self, path: &Path, current_key: &PdfCacheKey) {
        let mut removed_doc_bytes = 0usize;
        self.docs.retain(|d| {
            let keep = d.key.path != path || &d.key == current_key;
            if !keep {
                removed_doc_bytes = removed_doc_bytes.saturating_add(d.raw_bytes);
            }
            keep
        });
        self.cached_doc_bytes = self.cached_doc_bytes.saturating_sub(removed_doc_bytes);
        let mut removed_bytes = 0usize;
        self.pages.retain(|p| {
            let keep = p.key.doc.path != path || &p.key.doc == current_key;
            if !keep {
                removed_bytes = removed_bytes.saturating_add(p.bytes);
            }
            keep
        });
        self.stats.cached_bytes = self.stats.cached_bytes.saturating_sub(removed_bytes);
    }

    fn lookup_page(&mut self, key: &PdfPageKey) -> Option<Arc<DecodedImage>> {
        let pos = self.pages.iter().position(|p| &p.key == key)?;
        let entry = self.pages.remove(pos)?;
        let image = Arc::clone(&entry.image);
        self.pages.push_front(entry);
        self.stats.page_hits += 1;
        Some(image)
    }

    fn insert_page(&mut self, key: PdfPageKey, image: Arc<DecodedImage>) {
        let bytes = image.bgra.len();
        if let Some(pos) = self.pages.iter().position(|p| p.key == key)
            && let Some(old) = self.pages.remove(pos)
        {
            self.stats.cached_bytes = self.stats.cached_bytes.saturating_sub(old.bytes);
        }
        if bytes > self.max_bytes {
            return;
        }
        while !self.pages.is_empty()
            && (self.pages.len() >= self.max_pages
                || self.stats.cached_bytes.saturating_add(bytes) > self.max_bytes)
        {
            if let Some(evicted) = self.pages.pop_back() {
                self.stats.cached_bytes = self.stats.cached_bytes.saturating_sub(evicted.bytes);
            }
        }
        self.stats.cached_bytes = self.stats.cached_bytes.saturating_add(bytes);
        self.pages.push_front(CachedPdfPage { key, image, bytes });
    }
}

#[derive(Debug, Clone)]
pub enum PdfRenderOutcome {
    Rendered {
        page: usize,
        total_pages: usize,
        image: Arc<DecodedImage>,
        version_label: String,
        title: Option<String>,
        author: Option<String>,
    },
    Encrypted,
    InvalidOrUnsupported,
}

/// Bounded PDF renderer with multi-document + multi-page LRU caching.
/// Owned exclusively (`&mut self`) by the preview worker thread (no `Mutex`).
pub struct PdfRenderer {
    cache: PdfCacheState,
}

impl Default for PdfRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl PdfRenderer {
    pub fn new() -> Self {
        Self::with_limits(MAX_CACHED_DOCS, MAX_CACHED_PAGES, MAX_PDF_CACHE_BYTES)
    }

    pub fn with_limits(max_docs: usize, max_pages: usize, max_bytes: usize) -> Self {
        Self {
            cache: PdfCacheState::new(max_docs, max_pages, max_bytes),
        }
    }

    pub fn stats(&self) -> PdfCacheStats {
        self.cache.stats
    }

    /// Loads (or reuses cached) `path` and renders `requested_page` (0-indexed, clamped).
    pub fn render_page(
        &mut self,
        path: &Path,
        size_bytes: u64,
        requested_page: usize,
        max_dim: u32,
    ) -> PdfRenderOutcome {
        if size_bytes == 0 || size_bytes > MAX_PDF_FILE_BYTES {
            return PdfRenderOutcome::InvalidOrUnsupported;
        }
        let modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let doc_key = PdfCacheKey {
            path: path.to_path_buf(),
            size_bytes,
            modified,
        };

        let (total_pages, version_label, title, author) =
            match self.cache.get_or_load_doc(path, size_bytes, &doc_key) {
                Ok(doc) => (
                    doc.total_pages,
                    doc.version_label.clone(),
                    doc.title.clone(),
                    doc.author.clone(),
                ),
                Err(outcome) => return outcome,
            };

        if total_pages == 0 {
            return PdfRenderOutcome::InvalidOrUnsupported;
        }
        let page_idx = requested_page.min(total_pages - 1);
        let page_key = PdfPageKey {
            doc: doc_key,
            page_idx,
            max_dim,
        };

        // Fast path: zero-copy Arc hit from multi-document page LRU cache.
        if let Some(image) = self.cache.lookup_page(&page_key) {
            return PdfRenderOutcome::Rendered {
                page: page_idx,
                total_pages,
                image,
                version_label,
                title,
                author,
            };
        }

        let Some(doc) = self.cache.docs.front() else {
            return PdfRenderOutcome::InvalidOrUnsupported;
        };
        let rendered = catch_unwind(AssertUnwindSafe(|| {
            let page = doc.pdf.pages().get(page_idx)?;
            let (pw, ph) = page.render_dimensions();
            let scale = compute_pdf_scale(pw, ph, max_dim)?;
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

        let Some(image) = rendered.map(Arc::new) else {
            return PdfRenderOutcome::InvalidOrUnsupported;
        };

        self.cache.stats.page_renders += 1;
        self.cache.insert_page(page_key, Arc::clone(&image));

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

fn read_bounded_pdf(path: &Path, _size_hint: u64) -> Option<Vec<u8>> {
    let raw = read_regular_file_bounded(path, MAX_PDF_FILE_BYTES)?;
    if raw.is_empty() {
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

/// Decodes a PDF info-dictionary string (UTF-16BE BOM or UTF-8/ASCII) cleanly,
/// bounded to `MAX_PDF_META_BYTES` to prevent huge metadata string allocations.
pub fn decode_pdf_text_string(bytes: &[u8]) -> Option<String> {
    let bounded = &bytes[..bytes.len().min(MAX_PDF_META_BYTES)];
    let decoded = if bounded.len() >= 2 && bounded[0] == 0xFE && bounded[1] == 0xFF {
        let units: Vec<u16> = bounded[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bounded).into_owned()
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

        let mut renderer = PdfRenderer::new();
        let first = renderer.render_page(&p1, b1.len() as u64, 0, 200);
        let second = renderer.render_page(&p1, b1.len() as u64, 0, 200);
        match (first, second) {
            (
                PdfRenderOutcome::Rendered { image: a, .. },
                PdfRenderOutcome::Rendered { image: b, .. },
            ) => assert_eq!(a, b, "cached page must match freshly rendered page"),
            other => panic!("expected rendered outcomes, got {other:?}"),
        }

        // Switching to p2 renders yellow (R>220, G>220, B<20 in BGRA)
        match renderer.render_page(&p2, b2.len() as u64, 0, 200) {
            PdfRenderOutcome::Rendered { image, .. } => {
                let mid = ((image.height / 2) * image.width + (image.width / 2)) as usize * 4;
                assert!(image.bgra[mid] < 20 && image.bgra[mid + 1] > 220 && image.bgra[mid + 2] > 220);
            }
            other => panic!("expected rendered p2, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pdf_renderer_caches_across_documents_dimensions_and_enforces_byte_budget() {
        let dir = std::env::temp_dir().join("renku_ql_pdf_multidoc_cache_test");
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
            out.extend_from_slice(
                format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
            );
            for off in offs {
                out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
            }
            out.extend_from_slice(
                format!(
                    "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                    objs.len() + 1
                )
                .as_bytes(),
            );
            out
        };

        let p1 = dir.join("doc1.pdf");
        let p2 = dir.join("doc2.pdf");
        let b1 = make_pdf(0.0, 1.0, 0.0);
        let b2 = make_pdf(0.0, 0.0, 1.0);
        std::fs::write(&p1, &b1).unwrap();
        std::fs::write(&p2, &b2).unwrap();

        let mut renderer = PdfRenderer::new();
        let img1 = match renderer.render_page(&p1, b1.len() as u64, 0, 200) {
            PdfRenderOutcome::Rendered { image, .. } => image,
            other => panic!("expected rendered p1, got {other:?}"),
        };
        assert_eq!(renderer.stats().doc_loads, 1);
        assert_eq!(renderer.stats().page_renders, 1);
        assert_eq!(renderer.stats().page_hits, 0);

        // Switch to p2, then return to p1 -> zero re-parse, zero re-rasterize, zero pixel copy!
        let _ = renderer.render_page(&p2, b2.len() as u64, 0, 200);
        assert_eq!(renderer.stats().doc_loads, 2);
        assert_eq!(renderer.stats().page_renders, 2);

        let img1_again = match renderer.render_page(&p1, b1.len() as u64, 0, 200) {
            PdfRenderOutcome::Rendered { image, .. } => image,
            other => panic!("expected cached p1, got {other:?}"),
        };
        assert_eq!(renderer.stats().doc_loads, 2);
        assert_eq!(renderer.stats().page_renders, 2);
        assert_eq!(renderer.stats().page_hits, 1);
        assert!(
            std::sync::Arc::ptr_eq(&img1, &img1_again),
            "cache hit must return shared Arc<DecodedImage> without cloning pixels"
        );

        // Distinct max_dim must not return the stale 200px image
        let img1_hi = match renderer.render_page(&p1, b1.len() as u64, 0, 300) {
            PdfRenderOutcome::Rendered { image, .. } => image,
            other => panic!("expected 300px p1, got {other:?}"),
        };
        assert_eq!(img1_hi.width, 300);
        assert_eq!(renderer.stats().page_renders, 3);
        assert_eq!(renderer.stats().doc_loads, 2);

        // Bounded byte budget evicts oldest rasterized page cleanly
        let tiny_budget = 200 * 200 * 4 + 1024; // fits 1 page of 200x200 BGRA, not 2
        let mut bounded = PdfRenderer::with_limits(2, 16, tiny_budget);
        let _ = bounded.render_page(&p1, b1.len() as u64, 0, 200);
        let _ = bounded.render_page(&p2, b2.len() as u64, 0, 200);
        assert!(
            bounded.stats().cached_bytes <= tiny_budget,
            "cache must respect configured byte budget: {} > {}",
            bounded.stats().cached_bytes,
            tiny_budget
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
