// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust TrueType / OpenType (`.ttf` / `.otf`) font metadata inspector
//! and multi-size typographic specimen rasterizer powered by `ttf-parser` & `fontdue`.

use crate::bridge::{DecodedImage, read_regular_file_bounded};
use fontdue::{Font, FontSettings};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::OnceLock;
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

struct SpecimenContent {
    line1: String,
    line2: String,
    line3: String,
    pangram: String,
}

struct ScriptSpecimen {
    probes: &'static [char],
    alt_probes: &'static [char],
    line1: &'static str,
    line2: &'static str,
    line3: &'static str,
    pangram: &'static str,
}

const SCRIPT_SPECIMENS: &[ScriptSpecimen] = &[
    ScriptSpecimen {
        probes: &['A', 'E', 'O', 'T'],
        alt_probes: &['a', 'e', 'o', 't'],
        line1: "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        line2: "abcdefghijklmnopqrstuvwxyz",
        line3: "0123456789   !@#$%&*()+-=[]{};:'\",.<>?/",
        pangram: "The quick brown fox jumps over the lazy dog.",
    },
    ScriptSpecimen {
        probes: &['А', 'Е', 'О', 'Т'],
        alt_probes: &['а', 'е', 'о', 'т'],
        line1: "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ",
        line2: "абвгдеёжзийклмнопрстуфхцчшщъыьэюя",
        line3: "0123456789   !@#$%&*()+-=[]{};:'\",.<>?/",
        pangram: "Съешь же ещё этих мягких французских булок, да выпей чаю.",
    },
    ScriptSpecimen {
        probes: &['Α', 'Ε', 'Ο', 'Τ'],
        alt_probes: &['α', 'ε', 'ο', 'τ'],
        line1: "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡΣΤΥΦΧΨΩ",
        line2: "αβγδεζηθικλμνξοπρστυφχψω",
        line3: "0123456789   !@#$%&*()+-=[]{};:'\",.<>?/",
        pangram: "Ξεσκεπάζω την ψυχοφθόρα βδελυγμία.",
    },
    ScriptSpecimen {
        probes: &['ก', 'ข', 'ค', 'น'],
        alt_probes: &[],
        line1: "กขฃคฅฆงจฉชซฌญฎฏฐฑฒณดตถทธนบปผฝพฟภมยรลวศษสหฬอฮ",
        line2: "ะ า เ แ โ ใ ไ ำ   ๐๑๒๓๔๕๖๗๘๙   ฿ ฯ ๆ",
        line3: "0123456789   ()+-=[]{};:'\",.<>?/",
        pangram: "เป็นมนุษย์สุดประเสริฐเลิศคุณค่า กว่าบรรดาฝูงสัตว์เดรัจฉาน",
    },
    ScriptSpecimen {
        probes: &['א', 'ב', 'ג', 'ש'],
        alt_probes: &[],
        line1: "אבגדהוזחטיכלמנסעפצקרשת",
        line2: "ך ם ן ף ץ   0123456789",
        line3: "!@#$%&*()+-=[]{};:'\",.<>?/",
        pangram: "דג סקרן שט בים מאוכזב ולפתע מצא חברה",
    },
    ScriptSpecimen {
        probes: &['ا', 'ب', 'ت', 'م'],
        alt_probes: &[],
        line1: "ابتثجحخدذرزسشصضطظعغفقكلمنهوي",
        line2: "٠١٢٣٤٥٦٧٨٩   0123456789",
        line3: "، ؛ ؟ ! ( ) - + = : .",
        pangram: "أبجد هوز حطي كلمن سعفص قرشت ثخذ ضظغ",
    },
    ScriptSpecimen {
        probes: &['अ', 'क', 'ख', 'म'],
        alt_probes: &[],
        line1: "अआइईउऊएऐओऔ कखगघचछजझटठडढणतथदधनपफबभमयरलवशषसह",
        line2: "०१२३४५६७८९   0123456789",
        line3: "। ॥ ( ) - + = : , . ?",
        pangram: "कखगघङ चछजझञ टठडढण तथदधन पफबभम यरलवशषसह",
    },
    ScriptSpecimen {
        probes: &['あ', 'い', 'う', 'の'],
        alt_probes: &['ア', 'イ', 'ウ', 'カ'],
        line1: "あいうえおかきくけこさしすせそたちつてとなにぬねの",
        line2: "アイウエオカキクケコサシスセソタチツテトナニヌネノ",
        line3: "0123456789   「」・、。！？",
        pangram: "いろはにほへと ちりぬるを わかよたれそ つねならむ",
    },
    ScriptSpecimen {
        probes: &['가', '나', '다', '한'],
        alt_probes: &[],
        line1: "가나다라마바사아자차카타파하",
        line2: "거너더러머버서어저처커터퍼허",
        line3: "0123456789   !@#$%&*()+-=.,?",
        pangram: "다람쥐 헌 쳇바퀴에 타고파 키스의 고유조건은 입술끼리 만나야",
    },
    ScriptSpecimen {
        probes: &['永', '中', '文', '人'],
        alt_probes: &['一', '二', '三', '日'],
        line1: "永和九年 歲在癸丑 暮春之初 會於會稽山陰之蘭亭",
        line2: "天地玄黃 宇宙洪荒 日月盈昃 辰宿列張",
        line3: "〇一二三四五六七八九十   0123456789",
        pangram: "永和九年，歲在癸丑，暮春之初，會於會稽山陰之蘭亭。",
    },
];

fn ui_fallback_font() -> Option<&'static Font> {
    static UI_FALLBACK: OnceLock<Option<Font>> = OnceLock::new();
    UI_FALLBACK
        .get_or_init(|| {
            for candidate in [
                "/boot/system/data/fonts/ttfonts/NotoSans-Regular.ttf",
                "/boot/system/data/fonts/ttfonts/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
            ] {
                let path = Path::new(candidate);
                let Some(bytes) = read_regular_file_bounded(path, MAX_FONT_FILE_BYTES) else {
                    continue;
                };
                if let Ok(face) = Face::parse(&bytes, 0)
                    && face.units_per_em() >= MIN_FONT_UNITS_PER_EM
                    && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
                {
                    return Some(font);
                }
            }
            None
        })
        .as_ref()
}

fn is_sampleable_cmap_char(ch: char) -> bool {
    let cp = ch as u32;
    !ch.is_control()
        && !ch.is_whitespace()
        && !(0xE000..=0xF8FF).contains(&cp) // Private Use Area
        && !(0xFE00..=0xFE0F).contains(&cp) // Variation Selectors
        && !(0x200B..=0x200F).contains(&cp) // Zero-width / BiDi
        && !(0x202A..=0x202E).contains(&cp)
        && !(0x2066..=0x2069).contains(&cp)
}

fn collect_cmap_sample_chars(font: &Font) -> Vec<char> {
    let mut chars: Vec<char> = font
        .chars()
        .keys()
        .copied()
        .filter(|&c| is_sampleable_cmap_char(c))
        .collect();
    chars.sort_unstable();
    chars.truncate(160);
    chars
}

fn mapped_non_ws_count(has_char: &impl Fn(char) -> bool, text: &str) -> usize {
    text.chars()
        .filter(|&c| !c.is_whitespace() && has_char(c))
        .count()
}

fn matches_probe_set(has_char: &impl Fn(char) -> bool, probes: &[char]) -> bool {
    if probes.is_empty() {
        return false;
    }
    let hits = probes.iter().filter(|&&c| has_char(c)).count();
    hits >= probes.len().min(3)
}

fn build_cmap_specimen(cmap_chars: &[char]) -> SpecimenContent {
    let slice_line = |start: usize, count: usize| -> String {
        if start >= cmap_chars.len() {
            return String::new();
        }
        let end = (start + count).min(cmap_chars.len());
        let mut out = String::with_capacity((end - start) * 2);
        for (i, &ch) in cmap_chars[start..end].iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push(ch);
        }
        out
    };

    let line1 = slice_line(0, 26);
    let line2 = slice_line(26, 26);
    let line3 = slice_line(52, 26);
    let pangram = slice_line(0, 32);
    SpecimenContent {
        line1,
        line2,
        line3,
        pangram,
    }
}

fn select_specimen_content(
    has_char: impl Fn(char) -> bool,
    cmap_chars: &[char],
) -> SpecimenContent {
    for spec in SCRIPT_SPECIMENS {
        if matches_probe_set(&has_char, spec.probes)
            || matches_probe_set(&has_char, spec.alt_probes)
        {
            let mut line1 = spec.line1.to_string();
            let mut line2 = spec.line2.to_string();
            let mut line3 = spec.line3.to_string();
            let mut pangram = spec.pangram.to_string();

            // Adapt uppercase-only / lowercase-only display fonts automatically.
            if mapped_non_ws_count(&has_char, &line1) < 3
                && mapped_non_ws_count(&has_char, &line2) >= 3
            {
                line1 = line2.clone();
            }
            if mapped_non_ws_count(&has_char, &line2) < 3 {
                line2.clear();
            }
            if mapped_non_ws_count(&has_char, &line3) < 3 {
                line3.clear();
            }
            let base_hits = mapped_non_ws_count(&has_char, &pangram);
            let upper = pangram.to_uppercase();
            if mapped_non_ws_count(&has_char, &upper) > base_hits {
                pangram = upper;
            }
            if mapped_non_ws_count(&has_char, &pangram) < 4 {
                pangram = if !line1.is_empty() {
                    line1.clone()
                } else {
                    build_cmap_specimen(cmap_chars).pangram
                };
            }
            return SpecimenContent {
                line1,
                line2,
                line3,
                pangram,
            };
        }
    }

    build_cmap_specimen(cmap_chars)
}

struct TextStyle<'a> {
    font: &'a Font,
    fallback: Option<&'a Font>,
    size_px: f32,
    fg: [u8; 4],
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
        style: TextStyle<'_>,
        text: &str,
        origin: (f32, f32),
        max_x: f32,
    ) {
        let TextStyle {
            font,
            fallback,
            size_px,
            fg,
        } = style;
        let (start_x, baseline_y) = origin;
        let mut pen_x = start_x;
        for ch in text.chars().take(MAX_SPECIMEN_DRAW_CHARS) {
            if ch.is_whitespace() {
                let space_adv = if font.lookup_glyph_index(' ') != 0 {
                    font.metrics(' ', size_px).advance_width
                } else if let Some(fb) = fallback
                    && fb.lookup_glyph_index(' ') != 0
                {
                    fb.metrics(' ', size_px).advance_width
                } else {
                    size_px * 0.28
                };
                if space_adv.is_finite() && space_adv > 0.0 {
                    if pen_x + space_adv > max_x && pen_x > start_x {
                        break;
                    }
                    pen_x += space_adv;
                }
                continue;
            }

            let active_font = if font.lookup_glyph_index(ch) != 0 {
                font
            } else if let Some(fb) = fallback
                && fb.lookup_glyph_index(ch) != 0
            {
                fb
            } else {
                continue;
            };

            // Query cheap outline bounds BEFORE calling `font.rasterize`, which
            // allocates `vec![0.0f32; w * h + 3]` with no internal cap (QL-C2).
            let pre = active_font.metrics(ch, size_px);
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
            let (metrics, bitmap) = active_font.rasterize(ch, size_px);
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
        let ui_fallback = ui_fallback_font();
        let cmap_chars = collect_cmap_sample_chars(&font);
        let specimen = select_specimen_content(|c| font.lookup_glyph_index(c) != 0, &cmap_chars);

        let pad = 40.0;
        let max_x = (w as f32) - pad;
        let title = if style.eq_ignore_ascii_case("Regular") {
            family.clone()
        } else {
            format!("{family} {style}")
        };
        canvas.draw_text(
            TextStyle {
                font: &font,
                fallback: ui_fallback,
                size_px: 42.0,
                fg,
            },
            &title,
            (pad, 76.0),
            max_x,
        );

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
        canvas.draw_text(
            TextStyle {
                font: &font,
                fallback: ui_fallback,
                size_px: 16.0,
                fg: muted,
            },
            &meta_line,
            (pad, 108.0),
            max_x,
        );
        canvas.draw_hline(pad as usize, w - pad as usize, 126, rule);

        // Character set showcase (strictly native glyphs of the previewed font — no fallback)
        if !specimen.line1.is_empty() {
            canvas.draw_text(
                TextStyle {
                    font: &font,
                    fallback: None,
                    size_px: 24.0,
                    fg,
                },
                &specimen.line1,
                (pad, 174.0),
                max_x,
            );
        }
        if !specimen.line2.is_empty() {
            canvas.draw_text(
                TextStyle {
                    font: &font,
                    fallback: None,
                    size_px: 24.0,
                    fg,
                },
                &specimen.line2,
                (pad, 212.0),
                max_x,
            );
        }
        if !specimen.line3.is_empty() {
            canvas.draw_text(
                TextStyle {
                    font: &font,
                    fallback: None,
                    size_px: 22.0,
                    fg: muted,
                },
                &specimen.line3,
                (pad, 250.0),
                max_x,
            );
        }
        canvas.draw_hline(pad as usize, w - pad as usize, 274, rule);

        // Multi-size typographic waterfall (sizes tuned so even heavy display faces
        // render the complete pangram with comfortable right margin).
        let waterfall = [
            (14.0, 316.0),
            (18.0, 356.0),
            (22.0, 402.0),
            (28.0, 456.0),
            (34.0, 520.0),
        ];
        for (sz, y) in waterfall {
            let tag = format!("{:.0}", sz);
            canvas.draw_text(
                TextStyle {
                    font: &font,
                    fallback: ui_fallback,
                    size_px: 13.0,
                    fg: muted,
                },
                &tag,
                (pad, y),
                pad + 34.0,
            );
            canvas.draw_text(
                TextStyle {
                    font: &font,
                    fallback: None,
                    size_px: sz,
                    fg,
                },
                &specimen.pangram,
                (pad + 42.0, y),
                max_x,
            );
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

    #[test]
    fn selects_script_appropriate_and_cmap_fallback_specimens() {
        // 1. Standard Latin font selects Latin showcase & pangram.
        let latin = select_specimen_content(|c| c.is_ascii_graphic(), &[]);
        assert!(latin.line1.contains('A') && latin.line1.contains('Z'));
        assert!(latin.line2.contains('a') && latin.line2.contains('z'));
        assert!(latin.pangram.contains("quick brown fox"));

        // 2. Thai-only font (like NotoSerifThai-Thin.ttf) selects Thai glyphs, zero Latin letters.
        let is_thai = |c: char| ('\u{0E01}'..='\u{0E5B}').contains(&c);
        let thai_cmap: Vec<char> = ('\u{0E01}'..='\u{0E5B}').collect();
        let thai = select_specimen_content(is_thai, &thai_cmap);
        assert!(thai.line1.contains('ก') && thai.line1.contains('ฮ'));
        assert!(thai.pangram.chars().any(is_thai));
        assert!(!thai.line1.chars().any(|c| c.is_ascii_alphabetic()));
        assert!(!thai.pangram.chars().any(|c| c.is_ascii_alphabetic()));

        // 3. Uppercase-only Latin display font adapts pangram to uppercase.
        let is_caps = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
        let caps = select_specimen_content(is_caps, &[]);
        assert!(caps.pangram.contains("THE QUICK BROWN FOX"));

        // 4. Symbol / unlisted script font falls back to actual mapped cmap glyphs.
        let symbols: Vec<char> = ('\u{2190}'..='\u{21CF}').collect();
        let sym_spec = select_specimen_content(|c| symbols.contains(&c), &symbols);
        assert!(!sym_spec.line1.is_empty());
        assert!(!sym_spec.pangram.is_empty());
        assert!(sym_spec
            .pangram
            .chars()
            .filter(|c| !c.is_whitespace())
            .all(|c| symbols.contains(&c)));
    }
}
