// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Formatting, sibling navigation, and zoom math utilities for RenkuQuickLook.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MIN_ZOOM_PERCENT: u32 = 50;
pub const MAX_ZOOM_PERCENT: u32 = 400;
pub const ZOOM_STEP_PERCENT: u32 = 25;

pub fn clamp_zoom(percent: u32) -> u32 {
    percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT)
}

pub fn step_zoom(current: u32, delta_steps: i32) -> u32 {
    let cur = clamp_zoom(current) as i64;
    let next = cur + (delta_steps as i64) * (ZOOM_STEP_PERCENT as i64);
    clamp_zoom(next.clamp(0, i64::from(u32::MAX)) as u32)
}

/// Selects a crisp PDF rasterization edge cap based on the active zoom level,
/// staying strictly below `RenkuAtlas`'s 2048 px single-page limit so zoomed
/// PDF text stays sharp without overflowing the GPU atlas.
pub fn pdf_target_render_dim(zoom_percent: u32) -> u32 {
    match clamp_zoom(zoom_percent) {
        0..=100 => 1400,
        101..=150 => 1700,
        _ => 1950,
    }
}

/// Tracks zoom percentage and X/Y pan offsets (with clamped drag bounds) for
/// zoomable image, SVG, font specimen, and PDF sheets.
#[derive(Debug, Clone)]
pub struct PanZoomState {
    pub zoom_percent: u32,
    pub pan_x: f32,
    pub pan_y: f32,
    dragging: bool,
    drag_last: (f32, f32),
    max_pan: (f32, f32),
}

impl Default for PanZoomState {
    fn default() -> Self {
        Self::new()
    }
}

impl PanZoomState {
    pub fn new() -> Self {
        Self {
            zoom_percent: 100,
            pan_x: 0.0,
            pan_y: 0.0,
            dragging: false,
            drag_last: (0.0, 0.0),
            max_pan: (0.0, 0.0),
        }
    }

    pub fn reset(&mut self) {
        self.zoom_percent = 100;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = false;
        self.max_pan = (0.0, 0.0);
    }

    pub fn reset_pan(&mut self) {
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = false;
    }

    pub fn step_zoom(&mut self, delta_steps: i32) -> u32 {
        self.zoom_percent = step_zoom(self.zoom_percent, delta_steps);
        if self.zoom_percent <= 100 {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
        }
        self.zoom_percent
    }

    pub fn update_bounds(&mut self, content_w: f32, content_h: f32, vp_w: f32, vp_h: f32) {
        let max_x = ((content_w - vp_w) * 0.5).max(0.0);
        let max_y = ((content_h - vp_h) * 0.5).max(0.0);
        self.max_pan = (max_x, max_y);
        self.clamp_pan();
    }

    pub fn can_pan(&self) -> bool {
        self.max_pan.0 > 0.5 || self.max_pan.1 > 0.5
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn begin_drag(&mut self, x: f32, y: f32) -> bool {
        if !self.can_pan() {
            return false;
        }
        self.dragging = true;
        self.drag_last = (x, y);
        true
    }

    pub fn drag_to(&mut self, x: f32, y: f32) -> bool {
        if !self.dragging {
            return false;
        }
        let dx = x - self.drag_last.0;
        let dy = y - self.drag_last.1;
        self.drag_last = (x, y);
        if !dx.is_finite() || !dy.is_finite() {
            return false;
        }
        let prev = (self.pan_x, self.pan_y);
        self.pan_x += dx;
        self.pan_y += dy;
        self.clamp_pan();
        (self.pan_x - prev.0).abs() > 0.01 || (self.pan_y - prev.1).abs() > 0.01
    }

    pub fn scroll_pan(&mut self, dx: f32, dy: f32) -> bool {
        if !self.can_pan() {
            return false;
        }
        let prev = (self.pan_x, self.pan_y);
        self.pan_x += dx;
        self.pan_y += dy;
        self.clamp_pan();
        (self.pan_x - prev.0).abs() > 0.01 || (self.pan_y - prev.1).abs() > 0.01
    }

    pub fn end_drag(&mut self) {
        self.dragging = false;
    }

    fn clamp_pan(&mut self) {
        let (mx, my) = self.max_pan;
        self.pan_x = if mx > 0.0 { self.pan_x.clamp(-mx, mx) } else { 0.0 };
        self.pan_y = if my > 0.0 { self.pan_y.clamp(-my, my) } else { 0.0 };
    }
}

/// Maximum sibling directory entries indexed for `↑`/`↓` stepping so huge
/// directories (e.g. 50,000 files) never stall the UI thread on startup.
pub const MAX_SIBLING_ENTRIES: usize = 2000;

/// Formats a file's parent directory concisely for the status bar, abbreviating
/// `/boot/home` (or `$HOME`) to `~` and omitting the filename already displayed
/// in the window's title tab.
pub fn format_status_location(path: &Path) -> String {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(path);
    let raw = dir.to_string_lossy();
    let home = renku_kit::user_home_dir("/boot/home");
    let home_s = home.to_string_lossy();
    if !home_s.is_empty() && home_s != "/" {
        if raw == home_s {
            return "~".to_string();
        }
        let prefix = format!("{home_s}/");
        if let Some(rest) = raw.strip_prefix(&prefix) {
            return format!("~/{rest}");
        }
    }
    if raw == "/boot/home" {
        return "~".to_string();
    }
    if let Some(rest) = raw.strip_prefix("/boot/home/") {
        return format!("~/{rest}");
    }
    raw.into_owned()
}

/// Formats byte counts in IEC binary units (`B`, `KiB`, `MiB`, `GiB`).
pub fn format_iec_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a `SystemTime` as UTC `YYYY-MM-DD HH:MM`.
pub fn format_modified_utc(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    unix_secs_to_utc_minute(secs)
}

pub fn unix_secs_to_utc_minute(secs: i64) -> String {
    // Clamp extreme timestamps well inside Howard Hinnant's civil-date valid range
    // (`0001-01-01` .. `9999-12-31`) to avoid signed/unsigned wraparound.
    const MIN_SECS: i64 = -62_135_596_800;
    const MAX_SECS: i64 = 253_402_300_799;
    let clamped = secs.clamp(MIN_SECS, MAX_SECS);
    let days = clamped.div_euclid(86_400);
    let rem = clamped.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

/// Ordered sibling list in the same directory for `↑`/`↓` file stepping.
#[derive(Debug, Clone)]
pub struct SiblingList {
    entries: Vec<PathBuf>,
    current: usize,
}

impl SiblingList {
    pub fn from_path(target: &Path) -> Self {
        let mut entries = Vec::new();
        if let Some(parent) = target.parent()
            && let Ok(rd) = std::fs::read_dir(parent)
        {
            for entry in rd.flatten().take(MAX_SIBLING_ENTRIES * 2) {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && !name.starts_with('.')
                {
                    entries.push(p);
                    if entries.len() >= MAX_SIBLING_ENTRIES {
                        break;
                    }
                }
            }
        }
        entries.sort_by_key(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        });

        let current = if let Some(idx) = entries.iter().position(|p| p == target) {
            idx
        } else {
            entries.insert(0, target.to_path_buf());
            0
        };
        Self { entries, current }
    }

    pub fn current_path(&self) -> &Path {
        &self.entries[self.current]
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn index(&self) -> usize {
        self.current
    }

    pub fn step(&mut self, delta: isize) -> &Path {
        if !self.entries.is_empty() {
            let len = self.entries.len() as isize;
            self.current = (self.current as isize + delta).rem_euclid(len) as usize;
        }
        self.current_path()
    }

    pub fn peek_offset(&self, delta: isize) -> Option<&Path> {
        if self.entries.len() <= 1 {
            return None;
        }
        let len = self.entries.len() as isize;
        let idx = (self.current as isize + delta).rem_euclid(len) as usize;
        (idx != self.current).then(|| self.entries[idx].as_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_iec_sizes_and_utc_timestamps() {
        assert_eq!(format_iec_bytes(512), "512 B");
        assert_eq!(format_iec_bytes(2048), "2.0 KiB");
        assert_eq!(format_iec_bytes(2_516_582), "2.4 MiB");
        assert_eq!(format_iec_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
        assert_eq!(unix_secs_to_utc_minute(0), "1970-01-01 00:00");
        assert_eq!(unix_secs_to_utc_minute(1_766_677_200), "2025-12-25 15:40");
        assert_eq!(
            format_status_location(Path::new("/boot/home/Desktop/QuickLook Test/file.pdf")),
            "~/Desktop/QuickLook Test"
        );
        assert_eq!(format_status_location(Path::new("/boot/home/file.txt")), "~");
        assert_eq!(format_status_location(Path::new("/tmp/sample.rs")), "/tmp");
    }

    #[test]
    fn zoom_clamps_and_steps_within_bounds() {
        assert_eq!(step_zoom(100, 1), 125);
        assert_eq!(step_zoom(100, -1), 75);
        assert_eq!(step_zoom(50, -5), MIN_ZOOM_PERCENT);
        assert_eq!(step_zoom(400, 5), MAX_ZOOM_PERCENT);

        assert_eq!(pdf_target_render_dim(100), 1400);
        assert_eq!(pdf_target_render_dim(125), 1700);
        assert_eq!(pdf_target_render_dim(150), 1700);
        assert_eq!(pdf_target_render_dim(200), 1950);
        assert!(pdf_target_render_dim(400) < 2048);
    }

    #[test]
    fn pan_zoom_state_clamps_pan_and_resets_at_fit() {
        let mut pz = PanZoomState::new();
        pz.update_bounds(600.0, 400.0, 800.0, 500.0);
        assert!(!pz.can_pan());
        assert!(!pz.begin_drag(100.0, 100.0));

        // Zoom in so content exceeds viewport by 400px W and 300px H (max pan 200, 150)
        pz.step_zoom(4);
        assert_eq!(pz.zoom_percent, 200);
        pz.update_bounds(1200.0, 800.0, 800.0, 500.0);
        assert!(pz.can_pan());
        assert!(pz.begin_drag(100.0, 100.0));
        assert!(pz.drag_to(500.0, -300.0));
        assert!((pz.pan_x - 200.0).abs() < 1e-3);
        assert!((pz.pan_y - (-150.0)).abs() < 1e-3);
        pz.end_drag();

        // Zooming back to 100% centers cleanly
        pz.step_zoom(-4);
        assert_eq!(pz.zoom_percent, 100);
        assert_eq!((pz.pan_x, pz.pan_y), (0.0, 0.0));
    }

    #[test]
    fn sibling_list_sorts_case_insensitively_and_wraps() {
        let dir = std::env::temp_dir().join("renku_ql_siblings_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("alpha.txt");
        let b = dir.join("Beta.md");
        let c = dir.join("gamma.rs");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        std::fs::write(&c, "c").unwrap();
        std::fs::write(dir.join(".hidden"), "h").unwrap();

        let mut list = SiblingList::from_path(&b);
        assert_eq!(list.len(), 3);
        assert_eq!(list.index(), 1);
        assert_eq!(list.peek_offset(1), Some(c.as_path()));
        assert_eq!(list.peek_offset(-1), Some(a.as_path()));
        assert_eq!(list.peek_offset(0), None);
        assert_eq!(list.step(1), c.as_path());
        assert_eq!(list.step(1), a.as_path());
        assert_eq!(list.step(-1), c.as_path());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
