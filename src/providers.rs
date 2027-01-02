// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pluggable `QuickLookProvider` architecture for RenkuQuickLook:
//! - `ImageProvider` (Haiku `BTranslationRoster` + pure-Rust image decode fallback)
//! - `PdfProvider` (page count + `pdftoppm`/`BTranslationRoster` rasterizer)
//! - `TextMarkdownProvider` (64 KiB bounded read + binary guard + syntax highlighting)
//! - `MediaProvider` (MP4/WAV header metadata inspection + MediaPlayer action)
//! - `FolderAndMetadataProvider` (bounded 500-entry directory summary + BFS attrs)

use crate::animated;
use crate::bridge::{
    self, DecodedImage, MAX_PREVIEW_IMAGE_DIM, open_regular_file_nonblocking,
    read_regular_file_bounded,
};
use crate::font_preview;
use crate::format::{format_iec_bytes, format_modified_utc};
use crate::i18n::Catalog;
use crate::markdown::{MarkdownBlock, parse_markdown};
use crate::media::{MediaKind, extract_embedded_cover_art, format_short_duration};
use crate::pdf::{MAX_PDF_FILE_BYTES, MAX_PDF_RENDER_DIM, PdfRenderOutcome, PdfRenderer};
use crate::svg::{self, MAX_SVG_RENDER_DIM};
use crate::syntax::{HighlightSpan, highlight_document_cancellable, is_known_code_file};
use crate::table;
use image::{ImageReader, Limits};
use renku_kit::fast_image::{
    FastDecodeLimits, FastJpegOutcome, PixelOrder, fit_within_bounds, resize_4ch_bilinear,
    swap_rb_4ch_in_place, try_decode_jpeg_fit,
};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Hard cap on decoded source image dimensions for pure-Rust image fallback.
const MAX_RUST_IMAGE_SOURCE_DIM: u32 = 8192;
const MAX_RUST_IMAGE_SOURCE_PIXELS: u64 = 32_000_000;
const MAX_RUST_IMAGE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

/// Hard cap on bytes read into memory for text/source/Markdown previews (64 KiB).
pub const MAX_TEXT_PREVIEW_BYTES: usize = 64 * 1024;
/// Hard cap on lines displayed in text/source previews.
pub const MAX_TEXT_PREVIEW_LINES: usize = 400;
/// Hard cap on rendered blocks in a Markdown document preview.
pub const MAX_MARKDOWN_BLOCKS: usize = 250;
/// Hard cap on directory entries scanned for folder previews.
pub const MAX_FOLDER_SCAN_ENTRIES: usize = 500;
/// Hard cap on bytes read into memory for pure-Rust image decoding (32 MiB).
pub const MAX_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum PreviewBody {
    Image {
        image: Arc<DecodedImage>,
        original_dims: Option<(u32, u32)>,
    },
    AnimatedImage {
        frames: Vec<Arc<DecodedImage>>,
        delays_ms: Vec<u32>,
        original_dims: (u32, u32),
    },
    Svg {
        image: Arc<DecodedImage>,
        original_dims: (u32, u32),
        source_lines: Vec<Vec<HighlightSpan>>,
        truncated: bool,
        total_lines: usize,
    },
    Font {
        family: String,
        style: String,
        glyph_count: u16,
        specimen: Arc<DecodedImage>,
        details: Vec<(String, String)>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        numeric_cols: Vec<bool>,
        total_rows: usize,
        total_cols: usize,
        truncated: bool,
        source_lines: Vec<Vec<HighlightSpan>>,
        total_lines: usize,
    },
    Pdf {
        page: usize,
        total_pages: usize,
        rendered: Option<Arc<DecodedImage>>,
        summary_lines: Vec<String>,
    },
    Text {
        language_name: String,
        lines: Vec<Vec<HighlightSpan>>,
        truncated: bool,
        total_lines: usize,
    },
    Markdown {
        blocks: Vec<MarkdownBlock>,
        source_lines: Vec<Vec<HighlightSpan>>,
        truncated: bool,
        total_lines: usize,
    },
    Media {
        kind: MediaKind,
        format_label: String,
        duration_us: i64,
        codec_summary: String,
        title: Option<String>,
        artist: Option<String>,
        cover_art: Option<DecodedImage>,
        details: Vec<(String, String)>,
    },
    Folder {
        item_count: usize,
        capped: bool,
        total_bytes: u64,
        sample_entries: Vec<(String, bool, String)>,
    },
    Metadata {
        details: Vec<(String, String)>,
        bfs_attrs: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
pub struct PreviewDocument {
    pub path: PathBuf,
    pub file_name: String,
    pub kind_key: &'static str,
    pub format_label: String,
    pub size_bytes: u64,
    pub size_label: String,
    pub modified_label: String,
    pub mime_type: String,
    pub body: PreviewBody,
}

impl PreviewDocument {
    /// Toolbar subtitle (e.g. `Page 1 of 12 · 2.4 MiB`, `1920 × 1080 · 1.2 MiB`, `42 lines · 2.0 KiB`).
    pub fn toolbar_subtitle(&self, catalog: &Catalog) -> String {
        let tr_page = catalog.tr("Page");
        let tr_of = catalog.tr("of");
        let tr_items = catalog.tr("items");
        let tr_lines = catalog.tr("lines");
        let tr_rows = catalog.tr("rows");
        let tr_frames = catalog.tr("frames");
        let tr_glyphs = catalog.tr("glyphs");
        match &self.body {
            PreviewBody::Pdf { page, total_pages, .. } => {
                format!("{tr_page} {} {tr_of} {} · {}", page + 1, (*total_pages).max(1), self.size_label)
            }
            PreviewBody::Image { image, original_dims } => {
                let (w, h) = original_dims.unwrap_or((image.width, image.height));
                format!("{w} × {h} · {}", self.size_label)
            }
            PreviewBody::AnimatedImage { frames, original_dims, .. } => {
                let (w, h) = *original_dims;
                format!("{w} × {h} · {} {tr_frames} · {}", frames.len(), self.size_label)
            }
            PreviewBody::Svg { original_dims, .. } => {
                let (w, h) = *original_dims;
                format!("{w} × {h} · {}", self.size_label)
            }
            PreviewBody::Font { family, style, glyph_count, .. } => {
                format!("{family} {style} · {glyph_count} {tr_glyphs} · {}", self.size_label)
            }
            PreviewBody::Table { total_rows, total_cols, .. } => {
                format!("{total_rows} {tr_rows} × {total_cols} · {}", self.size_label)
            }
            PreviewBody::Text { total_lines, .. }
            | PreviewBody::Markdown { total_lines, .. } => {
                format!("{total_lines} {tr_lines} · {}", self.size_label)
            }
            PreviewBody::Folder { item_count, capped, .. } => {
                let plus = if *capped { "+" } else { "" };
                format!("{item_count}{plus} {tr_items} · {}", self.size_label)
            }
            PreviewBody::Media {
                format_label,
                duration_us,
                ..
            } => {
                if *duration_us > 0 {
                    format!(
                        "{format_label} · {} · {}",
                        format_short_duration(*duration_us),
                        self.size_label
                    )
                } else {
                    format!("{format_label} · {}", self.size_label)
                }
            }
            PreviewBody::Metadata { .. } => {
                format!("{} · {}", self.format_label, self.size_label)
            }
        }
    }

    pub fn is_media(&self) -> bool {
        matches!(self.body, PreviewBody::Media { .. })
    }

    pub fn is_animated(&self) -> bool {
        matches!(self.body, PreviewBody::AnimatedImage { .. })
    }

    pub fn is_image_or_pdf(&self) -> bool {
        matches!(
            self.body,
            PreviewBody::Image { .. }
                | PreviewBody::AnimatedImage { .. }
                | PreviewBody::Svg { .. }
                | PreviewBody::Font { .. }
                | PreviewBody::Pdf { .. }
        )
    }

    pub fn has_source_toggle(&self) -> bool {
        match &self.body {
            PreviewBody::Markdown { .. } | PreviewBody::Table { .. } => true,
            PreviewBody::Svg { source_lines, .. } => !source_lines.is_empty(),
            _ => false,
        }
    }

    /// Estimates the heap footprint of this preview document for byte-bounded
    /// background prefetch caching (counts decoded BGRA buffers accurately).
    pub fn estimated_memory_bytes(&self) -> usize {
        const BASE_DOC_OVERHEAD: usize = 8 * 1024;
        let body_bytes = match &self.body {
            PreviewBody::Image { image, .. } => image.bgra.len(),
            PreviewBody::AnimatedImage { frames, .. } => {
                frames.iter().map(|f| f.bgra.len()).sum()
            }
            PreviewBody::Svg { image, source_lines, .. } => {
                image.bgra.len() + source_lines.len() * 128
            }
            PreviewBody::Font { specimen, .. } => specimen.bgra.len(),
            PreviewBody::Table { rows, source_lines, .. } => {
                rows.len() * 256 + source_lines.len() * 128
            }
            PreviewBody::Pdf { rendered, .. } => {
                rendered.as_ref().map_or(0, |img| img.bgra.len())
            }
            PreviewBody::Text { lines, .. } => lines.len() * 128,
            PreviewBody::Markdown { blocks, source_lines, .. } => {
                blocks.len() * 256 + source_lines.len() * 128
            }
            PreviewBody::Media { cover_art, .. } => {
                cover_art.as_ref().map_or(0, |img| img.bgra.len())
            }
            PreviewBody::Folder { sample_entries, .. } => sample_entries.len() * 96,
            PreviewBody::Metadata { details, bfs_attrs } => {
                (details.len() + bfs_attrs.len()) * 96
            }
        };
        BASE_DOC_OVERHEAD.saturating_add(body_bytes)
    }

    /// Returns the primary decoded image suitable for clipboard image copy, if any.
    pub fn copyable_image(&self, anim_frame_idx: usize) -> Option<&DecodedImage> {
        match &self.body {
            PreviewBody::Image { image, .. } => Some(image.as_ref()),
            PreviewBody::AnimatedImage { frames, .. } => {
                frames.get(anim_frame_idx).or_else(|| frames.first()).map(Arc::as_ref)
            }
            PreviewBody::Svg { image, .. } => Some(image.as_ref()),
            PreviewBody::Font { specimen, .. } => Some(specimen.as_ref()),
            PreviewBody::Pdf { rendered: Some(img), .. } => Some(img.as_ref()),
            _ => None,
        }
    }

    /// Returns plain UTF-8 text to copy to `be_clipboard` for textual previews,
    /// falling back to the file path when no textual preview body exists.
    pub fn copyable_text(&self, prefer_source: bool) -> String {
        fn join_lines(lines: &[Vec<HighlightSpan>]) -> String {
            lines
                .iter()
                .map(|row| row.iter().map(|s| s.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        }
        match &self.body {
            PreviewBody::Text { lines, .. } => join_lines(lines),
            PreviewBody::Markdown { source_lines, .. } => join_lines(source_lines),
            PreviewBody::Svg { source_lines, .. } if prefer_source && !source_lines.is_empty() => {
                join_lines(source_lines)
            }
            PreviewBody::Table {
                headers,
                rows,
                source_lines,
                ..
            } => {
                if prefer_source {
                    join_lines(source_lines)
                } else {
                    let mut out = vec![headers.join("\t")];
                    for r in rows {
                        out.push(r.join("\t"));
                    }
                    out.join("\n")
                }
            }
            _ => self.path.display().to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PreviewOptions {
    pub page: usize,
    pub dark_mode: bool,
    pub render_max_dim: Option<u32>,
}

pub trait QuickLookProvider: Send {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument>;
}

#[derive(Debug, Clone)]
pub struct FileSummary {
    pub file_name: String,
    pub ext: String,
    pub is_dir: bool,
    pub is_regular_file: bool,
    pub size_bytes: u64,
    pub size_label: String,
    pub modified_label: String,
    pub mode: u32,
    pub mime_type: String,
    pub bfs_attrs: Vec<(String, String)>,
}

impl FileSummary {
    pub fn collect(path: &Path) -> Option<Self> {
        let md = std::fs::metadata(path).ok()?;
        let is_dir = md.is_dir();
        let is_regular_file = md.is_file();
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let size_bytes = if is_regular_file { md.len() } else { 0 };
        let modified_label = md
            .modified()
            .map(format_modified_utc)
            .unwrap_or_else(|_| "—".to_string());
        let (native_mime, bfs_attrs) = if is_dir || is_regular_file {
            bridge::read_mime_and_bfs_attrs(path)
        } else {
            (None, Vec::new())
        };
        let mime_type = native_mime.unwrap_or_else(|| infer_mime(is_dir, &ext));
        Some(Self {
            file_name,
            ext,
            is_dir,
            is_regular_file,
            size_bytes,
            size_label: format_iec_bytes(size_bytes),
            modified_label,
            mode: md.permissions().mode(),
            mime_type,
            bfs_attrs,
        })
    }
}

fn infer_mime(is_dir: bool, ext: &str) -> String {
    if is_dir {
        return "application/x-vnd.Be-directory".to_string();
    }
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "heic" | "heif" | "hif" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "svg" | "svgz" => "image/svg+xml",
        "hvif" => "image/x-hvif",
        "raw" | "dng" | "cr2" | "nef" | "arw" => "image/x-raw",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "md" | "markdown" => "text/markdown",
        "rs" => "text/x-rust",
        "c" | "h" | "cpp" | "cc" | "hpp" => "text/x-c++src",
        "py" => "text/x-python",
        "sh" | "bash" => "text/x-shellscript",
        "json" => "application/json",
        "toml" | "yaml" | "yml" | "ini" | "conf" | "txt" | "log" | "catkeys" | "rdef" | "recipe" => {
            "text/plain"
        }
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// 0. SVG / SVGZ vector graphics provider powered by pure-Rust `resvg`, with XML source toggle.
pub struct SvgProvider;

impl SvgProvider {
    fn is_svg(meta: &FileSummary) -> bool {
        matches!(meta.ext.as_str(), "svg" | "svgz")
            || meta.mime_type.eq_ignore_ascii_case("image/svg+xml")
    }
}

impl QuickLookProvider for SvgProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || !Self::is_svg(meta) || cancel.load(Ordering::Acquire) {
            return None;
        }
        let (decoded, original_dims) = svg::render_svg_file(path, meta.size_bytes, MAX_SVG_RENDER_DIM)?;
        if cancel.load(Ordering::Acquire) {
            return None;
        }

        // Plain `.svg` gets a bounded XML Source toggle; compressed `.svgz` stays visual-only.
        let (source_lines, truncated, total_lines) = if meta.ext != "svgz" {
            if let Some(mut f) = open_regular_file_nonblocking(path) {
                let mut raw = Vec::new();
                let _ = f.by_ref().take((MAX_TEXT_PREVIEW_BYTES + 1) as u64).read_to_end(&mut raw);
                let trunc = raw.len() > MAX_TEXT_PREVIEW_BYTES;
                if trunc {
                    raw.truncate(MAX_TEXT_PREVIEW_BYTES);
                }
                if !raw.iter().take(256).any(|&b| b == 0) {
                    let text = String::from_utf8_lossy(&raw);
                    let hl = highlight_document_cancellable(
                        path,
                        &text,
                        MAX_TEXT_PREVIEW_LINES,
                        opts.dark_mode,
                        cancel,
                    );
                    (hl.lines, trunc || hl.total_lines > MAX_TEXT_PREVIEW_LINES, hl.total_lines)
                } else {
                    (Vec::new(), false, 0)
                }
            } else {
                (Vec::new(), false, 0)
            }
        } else {
            (Vec::new(), false, 0)
        };

        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "Vector Graphic",
            format_label: if meta.ext == "svgz" {
                "SVGZ".to_string()
            } else {
                "SVG".to_string()
            },
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Svg {
                image: Arc::new(decoded),
                original_dims,
                source_lines,
                truncated,
                total_lines,
            },
        })
    }
}

/// 1. Image provider (`BTranslationRoster` on RenkuOS + animated GIF/WebP + pure-Rust `heif-oxide` & `image` fallbacks).
pub struct ImageProvider;

impl ImageProvider {
    fn is_image_candidate(meta: &FileSummary) -> bool {
        meta.mime_type.starts_with("image/")
            || matches!(
                meta.ext.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "avif" | "jxl" | "heic"
                    | "heif" | "hif" | "tif" | "tiff" | "psd" | "ico" | "icns" | "hvif" | "qoi"
                    | "ppm" | "tga" | "sgi" | "pcx" | "raw" | "dng" | "cr2" | "nef" | "arw"
            )
    }

    fn is_jpeg_candidate(meta: &FileSummary) -> bool {
        matches!(meta.ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif")
            || meta.mime_type == "image/jpeg"
    }

    fn is_heic_candidate(meta: &FileSummary) -> bool {
        matches!(meta.ext.as_str(), "heic" | "heif" | "hif")
            || matches!(meta.mime_type.as_str(), "image/heic" | "image/heif")
    }

    fn decode_fast_jpeg_outcome(raw: &[u8]) -> FastJpegOutcome {
        let limits = FastDecodeLimits {
            max_width: MAX_RUST_IMAGE_SOURCE_DIM,
            max_height: MAX_RUST_IMAGE_SOURCE_DIM,
            max_pixels: MAX_RUST_IMAGE_SOURCE_PIXELS,
            max_alloc_bytes: MAX_RUST_IMAGE_ALLOC_BYTES,
        };
        try_decode_jpeg_fit(
            raw,
            MAX_PREVIEW_IMAGE_DIM,
            MAX_PREVIEW_IMAGE_DIM,
            PixelOrder::Bgra,
            limits,
        )
    }

    fn fast_jpeg_to_preview(fast: renku_kit::fast_image::FastDecodedImage) -> (DecodedImage, (u32, u32)) {
        (
            DecodedImage {
                width: fast.width,
                height: fast.height,
                bgra: fast.pixels,
                translator_name: "JPEG".to_string(),
            },
            (fast.orig_width, fast.orig_height),
        )
    }

    fn dynamic_image_to_preview(
        img: image::DynamicImage,
        translator_name: String,
    ) -> Option<(DecodedImage, (u32, u32))> {
        let orig = (img.width(), img.height());
        if orig.0 == 0 || orig.1 == 0 {
            return None;
        }
        let (dst_w, dst_h) =
            fit_within_bounds(orig.0, orig.1, MAX_PREVIEW_IMAGE_DIM, MAX_PREVIEW_IMAGE_DIM);
        let full_rgba_bytes = u64::from(orig.0).checked_mul(u64::from(orig.1))?.checked_mul(4)?;
        let (w, h, mut bgra) = if !matches!(img, image::DynamicImage::ImageRgba8(_))
            && full_rgba_bytes > MAX_RUST_IMAGE_ALLOC_BYTES
            && (dst_w != orig.0 || dst_h != orig.1)
        {
            // Prevent full-res RGBA expansion beyond MAX_RUST_IMAGE_ALLOC_BYTES
            // on large 1-channel/3-channel images (e.g. Luma8 PNGs).
            let resized = img.thumbnail(MAX_PREVIEW_IMAGE_DIM, MAX_PREVIEW_IMAGE_DIM);
            let rgba = resized.into_rgba8();
            let (rw, rh) = rgba.dimensions();
            (rw, rh, rgba.into_raw())
        } else {
            let rgba = img.into_rgba8();
            let (sw, sh) = rgba.dimensions();
            let buf = if dst_w != sw || dst_h != sh {
                resize_4ch_bilinear(rgba.as_raw(), sw, sh, dst_w, dst_h, false)?
            } else {
                rgba.into_raw()
            };
            (dst_w, dst_h, buf)
        };
        // Convert RGBA -> BGRA for GPUI RenderImage on RenkuOS Blade using SIMD.
        swap_rb_4ch_in_place(&mut bgra);
        Some((
            DecodedImage {
                width: w,
                height: h,
                bgra,
                translator_name,
            },
            orig,
        ))
    }

    fn decode_heic_fallback(path: &Path, meta: &FileSummary) -> Option<(DecodedImage, (u32, u32))> {
        if meta.size_bytes == 0 || meta.size_bytes > MAX_IMAGE_FILE_BYTES {
            return None;
        }
        let raw = read_regular_file_bounded(path, MAX_IMAGE_FILE_BYTES)?;
        catch_unwind(AssertUnwindSafe(move || {
            let mut limits = heif_oxide::Limits::default();
            limits.max_pixels = 16_000_000;
            limits.max_grid_tiles = 128;
            limits.max_item_payload_bytes = MAX_IMAGE_FILE_BYTES as usize;
            limits.max_picture_memory_bytes = 64 * 1024 * 1024;

            let decoded = heif_oxide::decode_bytes_with(&raw, &limits).ok()?;
            let rgba = decoded.to_rgba8();
            let rgba_img = image::RgbaImage::from_raw(decoded.width, decoded.height, rgba)?;
            Self::dynamic_image_to_preview(
                image::DynamicImage::ImageRgba8(rgba_img),
                "HEIC (heif-oxide)".to_string(),
            )
        }))
        .ok()
        .flatten()
    }

    fn decode_rust_fallback_bytes(
        raw: &[u8],
        ext_label: String,
        try_fast_jpeg: bool,
    ) -> Option<(DecodedImage, (u32, u32))> {
        catch_unwind(AssertUnwindSafe(move || {
            if try_fast_jpeg {
                match Self::decode_fast_jpeg_outcome(raw) {
                    FastJpegOutcome::Decoded(fast) => return Some(Self::fast_jpeg_to_preview(fast)),
                    FastJpegOutcome::RejectedLimit => return None,
                    FastJpegOutcome::NotJpeg
                    | FastJpegOutcome::UnsupportedVariant
                    | FastJpegOutcome::DecodeError => {}
                }
            }
            let make_limits = || {
                let mut limits = Limits::default();
                limits.max_image_width = Some(MAX_RUST_IMAGE_SOURCE_DIM);
                limits.max_image_height = Some(MAX_RUST_IMAGE_SOURCE_DIM);
                limits.max_alloc = Some(MAX_RUST_IMAGE_ALLOC_BYTES);
                limits
            };
            let mut dim_reader = ImageReader::new(Cursor::new(raw))
                .with_guessed_format()
                .ok()?;
            dim_reader.limits(make_limits());
            let (sw, sh) = dim_reader.into_dimensions().ok()?;
            if sw == 0
                || sh == 0
                || sw > MAX_RUST_IMAGE_SOURCE_DIM
                || sh > MAX_RUST_IMAGE_SOURCE_DIM
                || u64::from(sw).saturating_mul(u64::from(sh)) > MAX_RUST_IMAGE_SOURCE_PIXELS
            {
                return None;
            }
            let mut reader = ImageReader::new(Cursor::new(raw))
                .with_guessed_format()
                .ok()?;
            reader.limits(make_limits());
            let img = reader.decode().ok()?;
            Self::dynamic_image_to_preview(img, ext_label)
        }))
        .ok()
        .flatten()
    }

    fn decode_rust_fallback(path: &Path, meta: &FileSummary) -> Option<(DecodedImage, (u32, u32))> {
        if meta.size_bytes == 0 || meta.size_bytes > MAX_IMAGE_FILE_BYTES {
            return None;
        }
        let raw = read_regular_file_bounded(path, MAX_IMAGE_FILE_BYTES)?;
        let ext_label = meta.ext.to_ascii_uppercase();
        Self::decode_rust_fallback_bytes(&raw, ext_label, true)
    }
}

impl QuickLookProvider for ImageProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        _opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || !Self::is_image_candidate(meta) || cancel.load(Ordering::Acquire) {
            return None;
        }
        // Multi-frame GIF / animated WebP decodes directly into an animated frame sequence.
        if let Some(seq) = animated::decode_animated_image(path, &meta.ext, meta.size_bytes, cancel) {
            return Some(PreviewDocument {
                path: path.to_path_buf(),
                file_name: meta.file_name.clone(),
                kind_key: "Image",
                format_label: seq.format_label,
                size_bytes: meta.size_bytes,
                size_label: meta.size_label.clone(),
                modified_label: meta.modified_label.clone(),
                mime_type: meta.mime_type.clone(),
                body: PreviewBody::AnimatedImage {
                    frames: seq.frames,
                    delays_ms: seq.delays_ms,
                    original_dims: seq.original_dims,
                },
            });
        }
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        // Fast single-read pure-Rust JPEG path: skips C++ BTranslationRoster on
        // standard JPEGs, hard-rejects security-limit violations / corrupt JPEGs
        // (never feeding hostile JPEGs to unbounded C++ translators), and reuses
        // `raw` directly for unsupported valid variants (zero double disk read).
        let (decoded, orig_dims) = if Self::is_jpeg_candidate(meta)
            && meta.size_bytes > 0
            && meta.size_bytes <= MAX_IMAGE_FILE_BYTES
        {
            let raw = read_regular_file_bounded(path, MAX_IMAGE_FILE_BYTES)?;
            let outcome = catch_unwind(AssertUnwindSafe(|| Self::decode_fast_jpeg_outcome(&raw)))
                .unwrap_or(FastJpegOutcome::DecodeError);
            match outcome {
                FastJpegOutcome::Decoded(fast) => {
                    let (img, dims) = Self::fast_jpeg_to_preview(fast);
                    (img, Some(dims))
                }
                FastJpegOutcome::RejectedLimit | FastJpegOutcome::DecodeError => return None,
                FastJpegOutcome::UnsupportedVariant => {
                    let (fallback, dims) = Self::decode_rust_fallback_bytes(
                        &raw,
                        meta.ext.to_ascii_uppercase(),
                        false,
                    )?;
                    (fallback, Some(dims))
                }
                FastJpegOutcome::NotJpeg => {
                    // Misnamed non-JPEG (e.g., PNG saved with .jpg extension).
                    if let Some(native) =
                        bridge::decode_via_translation_roster(path, MAX_PREVIEW_IMAGE_DIM)
                    {
                        let dims = (native.width, native.height);
                        (native, Some(dims))
                    } else {
                        let (fallback, dims) = Self::decode_rust_fallback_bytes(
                            &raw,
                            meta.ext.to_ascii_uppercase(),
                            false,
                        )?;
                        (fallback, Some(dims))
                    }
                }
            }
        } else if meta.size_bytes > 0
            && meta.size_bytes <= MAX_IMAGE_FILE_BYTES
            && let Some(native) = bridge::decode_via_translation_roster(path, MAX_PREVIEW_IMAGE_DIM)
        {
            let dims = (native.width, native.height);
            (native, Some(dims))
        } else if cancel.load(Ordering::Acquire) {
            return None;
        } else if Self::is_heic_candidate(meta) {
            let (heic_img, dims) = Self::decode_heic_fallback(path, meta)?;
            (heic_img, Some(dims))
        } else {
            let (fallback, dims) = Self::decode_rust_fallback(path, meta)?;
            (fallback, Some(dims))
        };
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let fmt = if decoded.translator_name.is_empty() {
            meta.ext.to_ascii_uppercase()
        } else {
            decoded.translator_name.clone()
        };
        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "Image",
            format_label: fmt,
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Image {
                image: Arc::new(decoded),
                original_dims: orig_dims,
            },
        })
    }
}

/// PDF provider: detects `%PDF-`, renders any page natively in pure Rust via `hayro`,
/// and falls back cleanly to `BTranslationRoster` or a metadata card for encrypted/malformed PDFs.
#[derive(Default)]
pub struct PdfProvider {
    renderer: PdfRenderer,
}

impl PdfProvider {
    pub fn new() -> Self {
        Self::default()
    }
    fn is_pdf(path: &Path, meta: &FileSummary) -> bool {
        if meta.ext == "pdf" || meta.mime_type == "application/pdf" {
            return true;
        }
        let Some(mut f) = open_regular_file_nonblocking(path) else {
            return false;
        };
        let mut magic = [0u8; 5];
        f.read_exact(&mut magic).is_ok() && &magic == b"%PDF-"
    }

    fn scan_pages_count(text: &str) -> Option<usize> {
        let mut max_count: Option<usize> = None;
        let mut offset = 0usize;
        while let Some(rel) = text[offset..].find("/Pages") {
            let pos = offset + rel;
            let after = text.as_bytes().get(pos + 6).copied();
            let valid_boundary = !matches!(after, Some(b) if b.is_ascii_alphanumeric());
            if valid_boundary {
                // Constrain scan strictly to the enclosing `<< ... >>` PDF dictionary.
                let search_back = pos.saturating_sub(512);
                let mut back_start = search_back;
                while back_start < pos && !text.is_char_boundary(back_start) {
                    back_start += 1;
                }
                let dict_start = text[back_start..pos]
                    .rfind("<<")
                    .map(|r| back_start + r)
                    .unwrap_or(back_start);

                let search_fwd = (pos + 512).min(text.len());
                let mut fwd_end = search_fwd;
                while fwd_end > pos && !text.is_char_boundary(fwd_end) {
                    fwd_end -= 1;
                }
                let dict_end = text[pos..fwd_end]
                    .find(">>")
                    .map(|r| pos + r)
                    .unwrap_or(fwd_end);

                let window = &text[dict_start..dict_end];
                if let Some(cidx) = window.find("/Count") {
                    let digits: String = window[cidx + 6..]
                        .trim_start()
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect();
                    if let Ok(n) = digits.parse::<usize>()
                        && n > 0
                    {
                        max_count = Some(max_count.map_or(n, |cur| cur.max(n)));
                    }
                }
            }
            offset = pos + 6;
        }
        max_count
    }

    fn count_page_markers(text: &str) -> usize {
        let mut count = 0usize;
        let bytes = text.as_bytes();
        let needle = b"/Type";
        let mut i = 0;
        while i + needle.len() < bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                let tail = text[i + needle.len()..].trim_start();
                if let Some(after) = tail.strip_prefix("/Page")
                    && !after.starts_with('s')
                    && !after.starts_with(|c: char| c.is_ascii_alphabetic())
                {
                    count += 1;
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
        count
    }

    fn estimate_page_count(path: &Path) -> usize {
        let Some(mut f) = open_regular_file_nonblocking(path) else {
            return 1;
        };
        let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
        // Bounded read: first 512 KiB + last 256 KiB (root `/Pages /Count` often lives in tail).
        const HEAD_CAP: u64 = 512 * 1024;
        const TAIL_CAP: u64 = 256 * 1024;

        let mut head = Vec::new();
        let _ = f.by_ref().take(HEAD_CAP).read_to_end(&mut head);
        let head_text = String::from_utf8_lossy(&head);
        let mut best_pages = Self::scan_pages_count(&head_text);

        if file_len > HEAD_CAP {
            let tail_start = file_len.saturating_sub(TAIL_CAP);
            if f.seek(SeekFrom::Start(tail_start)).is_ok() {
                let mut tail = Vec::new();
                let _ = f.by_ref().take(TAIL_CAP).read_to_end(&mut tail);
                let tail_text = String::from_utf8_lossy(&tail);
                if let Some(tail_count) = Self::scan_pages_count(&tail_text) {
                    best_pages = Some(best_pages.map_or(tail_count, |cur| cur.max(tail_count)));
                }
            }
        }

        if let Some(n) = best_pages {
            return n.max(1);
        }
        Self::count_page_markers(&head_text).max(1)
    }
}

impl QuickLookProvider for PdfProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || !Self::is_pdf(path, meta) || cancel.load(Ordering::Acquire) {
            return None;
        }

        let target_dim = opts.render_max_dim.unwrap_or(MAX_PDF_RENDER_DIM).clamp(512, 1950);
        let mut encrypted = false;
        let (clamped_page, total_pages, rendered, format_label, mut summary_lines) =
            match self
                .renderer
                .render_page(path, meta.size_bytes, opts.page, target_dim)
            {
                PdfRenderOutcome::Rendered {
                    page,
                    total_pages,
                    image,
                    version_label,
                    title,
                    author,
                } => {
                    let mut lines = Vec::new();
                    if let Some(t) = title {
                        lines.push(format!("Title: {t}"));
                    }
                    if let Some(a) = author {
                        lines.push(format!("Author: {a}"));
                    }
                    lines.push(format!("Pages: {total_pages}"));
                    lines.push(format!("Size: {}", meta.size_label));
                    (
                        page,
                        total_pages,
                        Some(image),
                        version_label,
                        lines,
                    )
                }
                outcome => {
                    if cancel.load(Ordering::Acquire) {
                        return None;
                    }
                    encrypted = matches!(outcome, PdfRenderOutcome::Encrypted);
                    let total_pages = Self::estimate_page_count(path);
                    let clamped = opts.page.min(total_pages.saturating_sub(1));
                    let native = if encrypted
                        || meta.size_bytes == 0
                        || meta.size_bytes > MAX_PDF_FILE_BYTES
                    {
                        None
                    } else {
                        bridge::decode_via_translation_roster(path, MAX_PREVIEW_IMAGE_DIM)
                            .map(Arc::new)
                    };
                    let fmt = native
                        .as_ref()
                        .filter(|r| !r.translator_name.is_empty())
                        .map(|r| format!("PDF · {}", r.translator_name))
                        .unwrap_or_else(|| "PDF".to_string());
                    let lines = vec![
                        format!("Pages: {total_pages}"),
                        format!("Size: {}", meta.size_label),
                        format!("MIME: {}", meta.mime_type),
                    ];
                    (clamped, total_pages, native, fmt, lines)
                }
            };

        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if encrypted {
            summary_lines.insert(0, "Password-protected PDF".to_string());
        }

        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "PDF Document",
            format_label,
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Pdf {
                page: clamped_page,
                total_pages,
                rendered,
                summary_lines,
            },
        })
    }
}

/// 3. Font specimen provider (`.ttf` / `.otf`) powered by `ttf-parser` & `fontdue`.
pub struct FontProvider;

impl FontProvider {
    fn is_font(meta: &FileSummary) -> bool {
        matches!(meta.ext.as_str(), "ttf" | "otf")
            || meta.mime_type.starts_with("font/")
            || meta.mime_type.eq_ignore_ascii_case("application/x-font-ttf")
            || meta.mime_type.eq_ignore_ascii_case("application/x-font-otf")
    }
}

impl QuickLookProvider for FontProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || !Self::is_font(meta) || cancel.load(Ordering::Acquire) {
            return None;
        }
        let specimen = font_preview::render_font_file(path, meta.size_bytes, opts.dark_mode)?;
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let fmt = if meta.ext == "otf" {
            "OpenType".to_string()
        } else {
            "TrueType".to_string()
        };
        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "Font",
            format_label: fmt,
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Font {
                family: specimen.family,
                style: specimen.style,
                glyph_count: specimen.glyph_count,
                specimen: Arc::new(specimen.image),
                details: specimen.details,
            },
        })
    }
}

/// 4. CSV / TSV tabular preview provider with Source view toggle.
pub struct TableProvider;

impl TableProvider {
    fn is_table(meta: &FileSummary) -> bool {
        matches!(meta.ext.as_str(), "csv" | "tsv")
            || matches!(
                meta.mime_type.as_str(),
                "text/csv" | "text/tab-separated-values"
            )
    }
}

impl QuickLookProvider for TableProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || !Self::is_table(meta) || cancel.load(Ordering::Acquire) {
            return None;
        }
        let mut file = open_regular_file_nonblocking(path)?;
        let mut raw = Vec::with_capacity((meta.size_bytes as usize).min(MAX_TEXT_PREVIEW_BYTES + 1));
        file.by_ref()
            .take((MAX_TEXT_PREVIEW_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.iter().take(4096).any(|&b| b == 0) || cancel.load(Ordering::Acquire) {
            return None;
        }
        let bytes_truncated = raw.len() > MAX_TEXT_PREVIEW_BYTES;
        if bytes_truncated {
            raw.truncate(MAX_TEXT_PREVIEW_BYTES);
        }
        let text = String::from_utf8_lossy(&raw);
        let force_tab = meta.ext == "tsv" || meta.mime_type == "text/tab-separated-values";
        let parsed = table::parse_delimited_table(&text, force_tab)?;
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let hl = highlight_document_cancellable(
            path,
            &text,
            MAX_TEXT_PREVIEW_LINES,
            opts.dark_mode,
            cancel,
        );
        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "Spreadsheet",
            format_label: parsed.delimiter_label.to_string(),
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Table {
                headers: parsed.headers,
                rows: parsed.rows,
                numeric_cols: parsed.numeric_cols,
                total_rows: parsed.total_rows,
                total_cols: parsed.total_cols,
                truncated: parsed.truncated || bytes_truncated,
                source_lines: hl.lines,
                total_lines: hl.total_lines,
            },
        })
    }
}

/// Media provider (Audio / Video live playback via Haiku Media Kit + metadata & artwork).
pub struct MediaProvider;

impl MediaProvider {
    fn is_video(meta: &FileSummary) -> bool {
        meta.mime_type.starts_with("video/")
            || matches!(
                meta.ext.as_str(),
                "mp4" | "m4v" | "mkv" | "webm" | "mov" | "avi"
            )
    }

    fn is_audio(meta: &FileSummary) -> bool {
        meta.mime_type.starts_with("audio/")
            || matches!(
                meta.ext.as_str(),
                "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "aiff"
            )
    }

    fn is_media(meta: &FileSummary) -> bool {
        Self::is_video(meta) || Self::is_audio(meta)
    }

    /// Bounded header inspection for MP4 `ftyp` brand or WAV RIFF PCM parameters & duration.
    fn inspect_media_header(path: &Path, meta: &FileSummary) -> (Vec<(String, String)>, i64) {
        let mut details = vec![
            ("Format".to_string(), meta.ext.to_ascii_uppercase()),
            ("MIME".to_string(), meta.mime_type.clone()),
            ("Size".to_string(), meta.size_label.clone()),
        ];
        let mut duration_us: i64 = 0;
        let Some(mut f) = open_regular_file_nonblocking(path) else {
            return (details, duration_us);
        };
        let mut hdr = [0u8; 64];
        let Ok(n) = f.read(&mut hdr) else {
            return (details, duration_us);
        };
        // MP4 / ISO BMFF `ftyp` box
        if n >= 12 && &hdr[4..8] == b"ftyp" {
            let brand = String::from_utf8_lossy(&hdr[8..12]).trim().to_string();
            if !brand.is_empty() {
                details.push(("Container Brand".to_string(), brand));
            }
        }
        // WAV RIFF PCM header
        if n >= 44 && &hdr[0..4] == b"RIFF" && &hdr[8..12] == b"WAVE" && &hdr[12..16] == b"fmt " {
            let channels = u16::from_le_bytes([hdr[22], hdr[23]]);
            let sample_rate = u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
            let byte_rate = u32::from_le_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);
            let bits = u16::from_le_bytes([hdr[34], hdr[35]]);
            details.push((
                "Audio Stream".to_string(),
                format!("{channels} ch · {sample_rate} Hz · {bits}-bit PCM"),
            ));
            if byte_rate > 0 && meta.size_bytes > 44 {
                let data_bytes = meta.size_bytes - 44;
                duration_us = ((data_bytes as f64 / byte_rate as f64) * 1_000_000.0) as i64;
            }
        }
        (details, duration_us)
    }
}

impl QuickLookProvider for MediaProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        _opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || !Self::is_media(meta) || cancel.load(Ordering::Acquire) {
            return None;
        }
        let kind = if Self::is_video(meta) {
            MediaKind::Video
        } else {
            MediaKind::Audio
        };
        let (details, duration_us) = Self::inspect_media_header(path, meta);
        let fmt = if meta.ext.is_empty() {
            meta.mime_type.clone()
        } else {
            meta.ext.to_ascii_uppercase()
        };
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let cover_art = if kind == MediaKind::Audio {
            extract_embedded_cover_art(path)
        } else {
            None
        };
        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: match kind {
                MediaKind::Video => "Video",
                MediaKind::Audio => "Audio",
            },
            format_label: fmt.clone(),
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Media {
                kind,
                format_label: fmt.clone(),
                duration_us,
                codec_summary: fmt,
                title: None,
                artist: None,
                cover_art,
                details,
            },
        })
    }
}

/// Text / Source Code / Markdown provider with strict 64 KiB read cap and
/// binary NUL-byte guard.
pub struct TextMarkdownProvider;

impl QuickLookProvider for TextMarkdownProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if !meta.is_regular_file || cancel.load(Ordering::Acquire) {
            return None;
        }

        let mut file = open_regular_file_nonblocking(path)?;
        let mut raw = Vec::with_capacity((meta.size_bytes as usize).min(MAX_TEXT_PREVIEW_BYTES + 1));
        file.by_ref()
            .take((MAX_TEXT_PREVIEW_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .ok()?;

        // Reject binary files (NUL bytes in the first 4 KiB) even if extension is unknown.
        let probe_len = raw.len().min(4096);
        if raw[..probe_len].contains(&0) {
            return None;
        }

        // Trim an incomplete trailing UTF-8 sequence if `probe_len == 4096` landed mid-codepoint.
        let probe_str = match std::str::from_utf8(&raw[..probe_len]) {
            Ok(s) => Some(s),
            Err(err) if err.error_len().is_none() && probe_len < raw.len() => {
                std::str::from_utf8(&raw[..err.valid_up_to()]).ok()
            }
            Err(_) => None,
        };
        let first_line = probe_str
            .and_then(|s| s.lines().next())
            .unwrap_or("");
        let looks_text = is_known_code_file(path, first_line)
            || meta.mime_type.starts_with("text/")
            || matches!(meta.ext.as_str(), "txt" | "log" | "catkeys" | "csv")
            || meta.file_name.eq_ignore_ascii_case("Jamfile")
            || meta.file_name.eq_ignore_ascii_case("README")
            || meta.file_name.eq_ignore_ascii_case("LICENSE");

        if !looks_text {
            // Heuristic for extensionless files: allow only if >= 90% printable UTF-8.
            let sample = probe_str?;
            let printable = sample
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
                .count();
            if sample.is_empty() || printable * 10 < sample.chars().count() * 9 {
                return None;
            }
        }

        let truncated = raw.len() > MAX_TEXT_PREVIEW_BYTES;
        if truncated {
            raw.truncate(MAX_TEXT_PREVIEW_BYTES);
        }
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let content = String::from_utf8_lossy(&raw);
        let highlighted = highlight_document_cancellable(
            path,
            &content,
            MAX_TEXT_PREVIEW_LINES,
            opts.dark_mode,
            cancel,
        );
        let is_markdown = matches!(meta.ext.as_str(), "md" | "markdown")
            || meta.mime_type == "text/markdown";

        if is_markdown {
            let blocks = parse_markdown(&content, opts.dark_mode, MAX_MARKDOWN_BLOCKS);
            return Some(PreviewDocument {
                path: path.to_path_buf(),
                file_name: meta.file_name.clone(),
                kind_key: "File",
                format_label: "Markdown".to_string(),
                size_bytes: meta.size_bytes,
                size_label: meta.size_label.clone(),
                modified_label: meta.modified_label.clone(),
                mime_type: meta.mime_type.clone(),
                body: PreviewBody::Markdown {
                    blocks,
                    source_lines: highlighted.lines,
                    truncated: truncated || highlighted.total_lines > MAX_TEXT_PREVIEW_LINES,
                    total_lines: highlighted.total_lines,
                },
            });
        }

        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "File",
            format_label: highlighted.language_name.clone(),
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Text {
                language_name: highlighted.language_name,
                lines: highlighted.lines,
                truncated: truncated || highlighted.total_lines > MAX_TEXT_PREVIEW_LINES,
                total_lines: highlighted.total_lines,
            },
        })
    }
}

/// 5. Fallback provider for directories and unknown/binary files (bounded scan + BFS attrs).
pub struct FolderAndMetadataProvider;

impl QuickLookProvider for FolderAndMetadataProvider {
    fn load(
        &mut self,
        path: &Path,
        meta: &FileSummary,
        _opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if meta.is_dir {
            let mut item_count = 0usize;
            let mut total_bytes = 0u64;
            let mut capped = false;
            let mut sample_entries = Vec::new();

            if let Ok(rd) = std::fs::read_dir(path) {
                for entry in rd.flatten() {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    if item_count >= MAX_FOLDER_SCAN_ENTRIES {
                        capped = true;
                        break;
                    }
                    item_count += 1;
                    let md = entry.metadata().ok();
                    let is_dir = md.as_ref().is_some_and(|m| m.is_dir());
                    let sz = md.as_ref().map(|m| if m.is_dir() { 0 } else { m.len() }).unwrap_or(0);
                    total_bytes = total_bytes.saturating_add(sz);
                    if sample_entries.len() < 30 {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let sz_label = if is_dir {
                            "Folder".to_string()
                        } else {
                            format_iec_bytes(sz)
                        };
                        sample_entries.push((name, is_dir, sz_label));
                    }
                }
            }
            sample_entries.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()))
            });

            return Some(PreviewDocument {
                path: path.to_path_buf(),
                file_name: meta.file_name.clone(),
                kind_key: "Folder",
                format_label: "Folder".to_string(),
                size_bytes: total_bytes,
                size_label: format_iec_bytes(total_bytes),
                modified_label: meta.modified_label.clone(),
                mime_type: meta.mime_type.clone(),
                body: PreviewBody::Folder {
                    item_count,
                    capped,
                    total_bytes,
                    sample_entries,
                },
            });
        }

        let perms = format!("{:04o}", meta.mode & 0o7777);
        let details = vec![
            ("File Type".to_string(), meta.mime_type.clone()),
            ("Size".to_string(), meta.size_label.clone()),
            ("Permissions".to_string(), perms),
            ("Modified".to_string(), meta.modified_label.clone()),
            ("Location".to_string(), path.display().to_string()),
        ];

        Some(PreviewDocument {
            path: path.to_path_buf(),
            file_name: meta.file_name.clone(),
            kind_key: "File",
            format_label: meta.mime_type.clone(),
            size_bytes: meta.size_bytes,
            size_label: meta.size_label.clone(),
            modified_label: meta.modified_label.clone(),
            mime_type: meta.mime_type.clone(),
            body: PreviewBody::Metadata {
                details,
                bfs_attrs: meta.bfs_attrs.clone(),
            },
        })
    }
}

/// Ordered provider chain driving Quick Look previews with cancellation safety.
pub struct QuickLookEngine {
    providers: Vec<Box<dyn QuickLookProvider>>,
}

impl QuickLookEngine {
    pub fn default_renku() -> Self {
        Self {
            providers: vec![
                Box::new(SvgProvider),
                Box::new(ImageProvider),
                Box::new(PdfProvider::new()),
                Box::new(FontProvider),
                Box::new(MediaProvider),
                Box::new(TableProvider),
                Box::new(TextMarkdownProvider),
                Box::new(FolderAndMetadataProvider),
            ],
        }
    }

    pub fn load_preview(
        &mut self,
        path: &Path,
        page: usize,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        self.load_preview_with_options(
            path,
            PreviewOptions {
                page,
                dark_mode: false,
                render_max_dim: None,
            },
            cancel,
        )
    }

    pub fn load_preview_with_options(
        &mut self,
        path: &Path,
        opts: PreviewOptions,
        cancel: &AtomicBool,
    ) -> Option<PreviewDocument> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let meta = FileSummary::collect(path)?;
        for provider in &mut self.providers {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(doc) = provider.load(path, &meta, opts, cancel) {
                return Some(doc);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_provider_caps_oversized_files_and_highlights_code() {
        let dir = std::env::temp_dir().join("renku_ql_text_cap_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let big_rs = dir.join("big.rs");
        let chunk = "pub fn demo() -> u32 { 42 } // comment\n";
        let big_content = chunk.repeat(4000); // > 150 KiB (> 64 KiB cap)
        std::fs::write(&big_rs, &big_content).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine.load_preview(&big_rs, 0, &cancel).expect("text preview");
        match doc.body {
            PreviewBody::Text {
                language_name,
                lines,
                truncated,
                ..
            } => {
                assert_eq!(language_name, "Rust");
                assert!(truncated);
                assert!(lines.len() <= MAX_TEXT_PREVIEW_LINES);
                assert!(!lines[0].is_empty());
            }
            other => panic!("expected Text preview, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_files_render_as_structured_markdown_with_source_fallback() {
        let dir = std::env::temp_dir().join("renku_ql_md_provider_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let md_path = dir.join("guide.md");
        std::fs::write(&md_path, "# Hello\n\n```rust\nlet x = 1;\n```\n").unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine.load_preview(&md_path, 0, &cancel).expect("md preview");
        match doc.body {
            PreviewBody::Markdown {
                blocks,
                source_lines,
                ..
            } => {
                assert_eq!(blocks.len(), 2);
                assert!(matches!(blocks[0], MarkdownBlock::Heading { level: 1, .. }));
                assert!(matches!(blocks[1], MarkdownBlock::CodeBlock { .. }));
                assert!(!source_lines.is_empty());
            }
            other => panic!("expected Markdown preview, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_image_and_binary_files_fall_back_safely_to_metadata() {
        let dir = std::env::temp_dir().join("renku_ql_corrupt_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let corrupt_png = dir.join("broken.png");
        std::fs::write(&corrupt_png, [0x89, 0x50, 0x4e, 0x47, 0x00, 0x00, 0xff, 0xfe]).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine
            .load_preview(&corrupt_png, 0, &cancel)
            .expect("metadata fallback");
        assert!(matches!(doc.body, PreviewBody::Metadata { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_jpeg_uses_fast_bgra_decode_and_preserves_original_dims() {
        let dir = std::env::temp_dir().join(format!("renku_ql_jpg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let jpg_path = dir.join("photo.jpg");
        let img = image::RgbImage::from_pixel(2400, 1200, image::Rgb([220, 100, 40]));
        img.save(&jpg_path).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine.load_preview(&jpg_path, 0, &cancel).expect("jpg preview");
        match doc.body {
            PreviewBody::Image {
                image,
                original_dims,
            } => {
                assert_eq!(original_dims, Some((2400, 1200)));
                assert_eq!((image.width, image.height), (MAX_PREVIEW_IMAGE_DIM, 512));
                let px = &image.bgra[0..4];
                assert!((px[0] as i16 - 40).abs() <= 6, "B wrong: {px:?}");
                assert!((px[1] as i16 - 100).abs() <= 6, "G wrong: {px:?}");
                assert!((px[2] as i16 - 220).abs() <= 6, "R wrong: {px:?}");
                assert_eq!(px[3], 255);
            }
            other => panic!("expected Image preview, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_png_decodes_to_bgra_image_preview() {
        let dir = std::env::temp_dir().join("renku_ql_png_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let png_path = dir.join("sample.png");
        let img = image::RgbaImage::from_pixel(16, 8, image::Rgba([0x33, 0x66, 0x98, 0xff]));
        img.save(&png_path).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine.load_preview(&png_path, 0, &cancel).expect("png preview");
        match doc.body {
            PreviewBody::Image { image, .. } => {
                assert_eq!(image.width, 16);
                assert_eq!(image.height, 8);
                // First pixel in BGRA: B=0x98, G=0x66, R=0x33, A=0xff
                assert_eq!(&image.bgra[0..4], &[0x98, 0x66, 0x33, 0xff]);
            }
            other => panic!("expected Image preview, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pdf_media_folder_and_cancellation_behave_accurately() {
        let dir = std::env::temp_dir().join("renku_ql_misc_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pdf = dir.join("spec.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n1 0 obj << /Type /Pages /Count 2 >>\n2 0 obj << /Type /Page >>\n3 0 obj << /Type /Page >>\n").unwrap();

        let mp4 = dir.join("clip.mp4");
        std::fs::write(&mp4, b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41").unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);

        let pdf_doc = engine.load_preview(&pdf, 0, &cancel).expect("pdf");
        match pdf_doc.body {
            PreviewBody::Pdf { total_pages, .. } => assert_eq!(total_pages, 2),
            other => panic!("expected Pdf, got {other:?}"),
        }

        let mp4_doc = engine.load_preview(&mp4, 0, &cancel).expect("mp4");
        match mp4_doc.body {
            PreviewBody::Media { details, .. } => {
                assert!(details.iter().any(|(k, v)| k == "Container Brand" && v == "isom"));
            }
            other => panic!("expected Media, got {other:?}"),
        }

        let folder_doc = engine.load_preview(&dir, 0, &cancel).expect("folder");
        match folder_doc.body {
            PreviewBody::Folder { item_count, .. } => assert_eq!(item_count, 2),
            other => panic!("expected Folder, got {other:?}"),
        }

        // Cancellation short-circuits immediately
        cancel.store(true, Ordering::SeqCst);
        assert!(engine.load_preview(&pdf, 0, &cancel).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pdf_page_count_reads_tail_pages_count_beyond_512kib() {
        let dir = std::env::temp_dir().join("renku_ql_big_pdf_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pdf_path = dir.join("large_multipage.pdf");
        let mut bytes = Vec::with_capacity(620 * 1024);
        bytes.extend_from_slice(b"%PDF-1.4\n");
        for i in 1..=3 {
            bytes.extend_from_slice(format!("{i} 0 obj << /Type /Page >> endobj\n").as_bytes());
        }
        bytes.resize(600 * 1024, b' ');
        bytes.extend_from_slice(
            b"\n99 0 obj << /Type /Pages /Count 6 >> endobj\n\
              100 0 obj << /Type /Pages /Count 14 >> endobj\n%%EOF\n",
        );
        std::fs::write(&pdf_path, &bytes).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine.load_preview(&pdf_path, 0, &cancel).expect("pdf preview");
        match doc.body {
            PreviewBody::Pdf { total_pages, .. } => {
                assert_eq!(total_pages, 14, "must read root /Pages /Count 14 from tail");
            }
            other => panic!("expected Pdf preview, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_heic_decodes_to_bgra_image_preview_and_corrupt_heic_falls_back() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/flat_red_64.heic");
        assert!(fixture.exists(), "HEIC fixture missing");

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);
        let doc = engine.load_preview(&fixture, 0, &cancel).expect("heic preview");
        match doc.body {
            PreviewBody::Image { image, original_dims } => {
                assert_eq!(image.width, 64);
                assert_eq!(image.height, 64);
                assert_eq!(original_dims, Some((64, 64)));
                // Center pixel in BGRA for flat red: B low, G low, R high, A = 255
                let mid = (32 * 64 + 32) * 4;
                let (b, g, r, a) = (
                    image.bgra[mid],
                    image.bgra[mid + 1],
                    image.bgra[mid + 2],
                    image.bgra[mid + 3],
                );
                assert!(r > 200 && g < 40 && b < 40 && a == 255,
                    "expected red BGRA pixel, got B={b} G={g} R={r} A={a}");
            }
            other => panic!("expected Image preview for HEIC, got {other:?}"),
        }

        // Corrupt HEIC must fall back cleanly to Metadata without panicking
        let dir = std::env::temp_dir().join("renku_ql_corrupt_heic_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("broken.heic");
        std::fs::write(&bad, b"\x00\x00\x00\x18ftypheicCORRUPT").unwrap();
        let bad_doc = engine.load_preview(&bad, 0, &cancel).expect("fallback metadata");
        assert!(matches!(bad_doc.body, PreviewBody::Metadata { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Builds a valid, minimal 2-page PDF 1.4 with an exact xref table:
    /// - Page 1 (200x100 pt): solid red background.
    /// - Page 2 (200x100 pt): solid blue background + Helvetica text.
    fn build_two_page_test_pdf() -> Vec<u8> {
        let stream1 = b"1 0 0 rg 0 0 200 100 re f\n";
        let stream2 = b"0 0 1 rg 0 0 200 100 re f\n1 1 1 rg BT /F1 18 Tf 20 40 Td (RenkuOS) Tj ET\n";
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>".to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", stream1.len()).into_bytes(),
                stream1.to_vec(),
                b"endstream".to_vec(),
            ]
            .concat(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", stream2.len()).into_bytes(),
                stream2.to_vec(),
                b"endstream".to_vec(),
            ]
            .concat(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn valid_multipage_pdf_renders_distinct_pages_in_pure_rust_bgra() {
        let dir = std::env::temp_dir().join("renku_ql_hayro_pdf_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pdf_path = dir.join("two_pages.pdf");
        std::fs::write(&pdf_path, build_two_page_test_pdf()).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);

        // Page 0: red 2:1 landscape page
        let doc0 = engine.load_preview(&pdf_path, 0, &cancel).expect("pdf page 0");
        match doc0.body {
            PreviewBody::Pdf {
                page,
                total_pages,
                rendered,
                ..
            } => {
                assert_eq!(page, 0);
                assert_eq!(total_pages, 2);
                let img = rendered.expect("page 0 must render via pure-Rust PDF rasterizer");
                assert!(img.width > img.height, "200x100 page must be landscape");
                let mid = ((img.height / 2) * img.width + (img.width / 2)) as usize * 4;
                let (b, g, r, a) = (img.bgra[mid], img.bgra[mid + 1], img.bgra[mid + 2], img.bgra[mid + 3]);
                assert!(
                    r > 220 && g < 20 && b < 20 && a == 255,
                    "page 0 center must be red in BGRA, got B={b} G={g} R={r} A={a}"
                );
            }
            other => panic!("expected Pdf preview, got {other:?}"),
        }

        // Page 1 (and clamped out-of-range page 99): blue background with white Helvetica text
        let doc1 = engine.load_preview(&pdf_path, 99, &cancel).expect("pdf page 1");
        match doc1.body {
            PreviewBody::Pdf {
                page,
                total_pages,
                rendered,
                ..
            } => {
                assert_eq!(page, 1, "out-of-range page must clamp to last page");
                assert_eq!(total_pages, 2);
                let img = rendered.expect("page 1 must render via pure-Rust PDF rasterizer");
                // Sample near top-left corner (away from white text) -> solid blue in BGRA
                let px_off = (4 * img.width + 4) as usize * 4;
                let (b, g, r, a) = (
                    img.bgra[px_off],
                    img.bgra[px_off + 1],
                    img.bgra[px_off + 2],
                    img.bgra[px_off + 3],
                );
                assert!(
                    b > 220 && g < 20 && r < 20 && a == 255,
                    "page 1 corner must be blue in BGRA, got B={b} G={g} R={r} A={a}"
                );
            }
            other => panic!("expected Pdf preview, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_dispatches_svg_csv_and_animated_gif_to_dedicated_providers() {
        use image::codecs::gif::{GifEncoder, Repeat};
        use image::{Delay, Frame, Rgba, RgbaImage};
        use std::io::Cursor;

        let dir = std::env::temp_dir().join("renku_ql_m1_providers_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut engine = QuickLookEngine::default_renku();
        let cancel = AtomicBool::new(false);

        let svg_path = dir.join("badge.svg");
        std::fs::write(
            &svg_path,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60"><rect width="120" height="60" fill="#336698"/></svg>"##,
        )
        .unwrap();
        let svg_doc = engine.load_preview(&svg_path, 0, &cancel).expect("svg");
        assert!(matches!(svg_doc.body, PreviewBody::Svg { .. }));
        assert!(svg_doc.has_source_toggle());

        let csv_path = dir.join("metrics.csv");
        std::fs::write(&csv_path, "Subsystem,FPS,CPU\nCompositor,60,0.7\nQuickLook,60,0.0\n").unwrap();
        let csv_doc = engine.load_preview(&csv_path, 0, &cancel).expect("csv");
        match &csv_doc.body {
            PreviewBody::Table {
                headers,
                rows,
                numeric_cols,
                ..
            } => {
                assert_eq!(headers, &["Subsystem", "FPS", "CPU"]);
                assert_eq!(rows.len(), 2);
                assert_eq!(numeric_cols, &[false, true, true]);
            }
            other => panic!("expected Table, got {other:?}"),
        }

        let gif_path = dir.join("spin.gif");
        let mut gbuf = Cursor::new(Vec::new());
        {
            let mut enc = GifEncoder::new(&mut gbuf);
            enc.set_repeat(Repeat::Infinite).unwrap();
            enc.encode_frames([
                Frame::from_parts(
                    RgbaImage::from_pixel(8, 8, Rgba([255, 0, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(60, 1),
                ),
                Frame::from_parts(
                    RgbaImage::from_pixel(8, 8, Rgba([0, 255, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(60, 1),
                ),
            ])
            .unwrap();
        }
        std::fs::write(&gif_path, gbuf.into_inner()).unwrap();
        let gif_doc = engine.load_preview(&gif_path, 0, &cancel).expect("gif");
        assert!(gif_doc.is_animated());
        assert!(gif_doc.copyable_image(0).is_some());
        assert!(gif_doc.copyable_image(1).is_some());

        // Copyable image & text contracts across visual vs tabular vs source modes.
        assert!(svg_doc.copyable_image(0).is_some());
        assert!(svg_doc.copyable_text(true).contains("<svg"));
        assert!(csv_doc.copyable_image(0).is_none());
        assert!(csv_doc.copyable_text(false).contains("Subsystem\tFPS\tCPU"));
        assert!(csv_doc.copyable_text(true).contains("Subsystem,FPS,CPU"));

        // Extensionless UTF-8 file where a 2-byte 'é' straddles byte 4096 must still preview as text.
        let utf8_path = dir.join("extensionless_notes");
        let mut utf8_bytes = vec![b'a'; 4095];
        utf8_bytes.extend_from_slice("é hello world\n".as_bytes());
        std::fs::write(&utf8_path, &utf8_bytes).unwrap();
        let utf8_doc = engine.load_preview(&utf8_path, 0, &cancel).expect("utf8 text");
        assert!(matches!(utf8_doc.body, PreviewBody::Text { .. }));

        // CRIT-03: FIFOs must NEVER block providers or pass prefetch eligibility.
        #[cfg(target_os = "linux")]
        {
            let fifo = dir.join("trap.svg");
            let status = std::process::Command::new("mkfifo").arg(&fifo).status();
            if status.is_ok_and(|s| s.success()) {
                assert!(!crate::loader::is_prefetch_eligible_path(&fifo));
                let fifo_doc = engine
                    .load_preview(&fifo, 0, &cancel)
                    .expect("FIFO falls back immediately to metadata card");
                assert!(matches!(fifo_doc.body, PreviewBody::Metadata { .. }));
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
