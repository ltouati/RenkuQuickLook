// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Safe Rust FFI bridge to Haiku's `BTranslationRoster`, `BNode`/`BNodeInfo`
//! BFS attributes, and Tracker `BMessageFilter` IPC (`'qltg'`, `'qlup'`).

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum decoded image preview edge length (`1024×1024` = 4 MiB BGRA).
pub const MAX_PREVIEW_IMAGE_DIM: u32 = 1024;

#[cfg(target_os = "haiku")]
#[inline]
fn path_to_cbytes(path: &Path) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes()
}

/// Opens a regular file with `O_NONBLOCK` on Unix/Haiku so FIFOs and blocking
/// device nodes never stall the decode worker thread, then verifies on the
/// opened file descriptor that the target is a regular file (`is_file()`).
pub fn open_regular_file_nonblocking(path: &Path) -> Option<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "haiku")]
        const O_NONBLOCK: i32 = 0x0080;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "haiku",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        )))]
        const O_NONBLOCK: i32 = 0;
        opts.custom_flags(O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(file)
}

/// Reads at most `max_bytes` from a verified regular file without blocking on
/// FIFOs/devices. Returns `None` if the file is non-regular or exceeds `max_bytes`.
pub fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = open_regular_file_nonblocking(path)?;
    let len = file.metadata().ok()?.len();
    if len > max_bytes {
        return None;
    }
    let cap = usize::try_from(len.min(max_bytes).min(4 * 1024 * 1024)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

/// Converts packed 4-byte RGBA pixels to BGRA in place for GPUI Blade `RenderImage`.
pub fn rgba_to_bgra_in_place(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub translator_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackerIpcEvent {
    Toggle(Option<PathBuf>),
    UpdateSelection(PathBuf),
}

#[cfg(target_os = "haiku")]
mod sys {
    use std::os::raw::c_char;

    unsafe extern "C" {
        pub fn renku_ql_decode_image_bgra(
            path: *const c_char,
            max_dim: u32,
            out_bgra: *mut u8,
            out_cap: u32,
            out_w: *mut u32,
            out_h: *mut u32,
            out_format: *mut c_char,
            format_cap: u32,
        ) -> i32;
        pub fn renku_ql_read_mime_and_attrs(
            path: *const c_char,
            mime_out: *mut c_char,
            mime_cap: u32,
            attrs_out: *mut c_char,
            attrs_cap: u32,
        ) -> i32;
        pub fn renku_ql_ipc_install() -> i32;
        pub fn renku_ql_ipc_wait(timeout_ms: u32) -> i32;
        pub fn renku_ql_ipc_poll(
            out_kind: *mut i32,
            out_path: *mut c_char,
            path_cap: u32,
        ) -> i32;
        pub fn renku_ql_ipc_remove();
        pub fn renku_ql_select_in_tracker(path: *const c_char) -> i32;
        pub fn renku_ql_list_supporting_apps(
            path: *const c_char,
            out_buf: *mut c_char,
            out_cap: u32,
        ) -> i32;
        pub fn renku_ql_open_with_app(
            app_sig: *const c_char,
            file_path: *const c_char,
        ) -> i32;
        pub fn renku_ql_copy_image_bgra(
            bgra: *const u8,
            width: u32,
            height: u32,
        ) -> i32;
    }
}

/// Decodes an image through Haiku's `BTranslationRoster` (supports PNG, JPEG,
/// WebP, AVIF, JXL, RAW, HEIC, HVIF, PSD, TIFF, GIF, BMP, PDFium, etc.).
pub fn decode_via_translation_roster(path: &Path, max_dim: u32) -> Option<DecodedImage> {
    let clamped = max_dim.clamp(1, MAX_PREVIEW_IMAGE_DIM);
    #[cfg(target_os = "haiku")]
    {
        use std::ffi::CString;
        use std::os::raw::c_char;

        let c_path = CString::new(path_to_cbytes(path)).ok()?;
        let cap = (clamped as usize).checked_mul(clamped as usize)?.checked_mul(4)?;
        let cap_u32 = u32::try_from(cap).ok()?;
        let mut buf = vec![0u8; cap];
        let mut out_w: u32 = 0;
        let mut out_h: u32 = 0;
        let mut fmt_buf = [0u8; 128];

        // SAFETY: all pointers and capacities match stack/heap allocations.
        let rc = unsafe {
            sys::renku_ql_decode_image_bgra(
                c_path.as_ptr(),
                clamped,
                buf.as_mut_ptr(),
                cap_u32,
                &mut out_w,
                &mut out_h,
                fmt_buf.as_mut_ptr().cast::<c_char>(),
                fmt_buf.len() as u32,
            )
        };
        if rc != 0 || out_w == 0 || out_h == 0 {
            return None;
        }
        let used = (out_w as usize).checked_mul(out_h as usize)?.checked_mul(4)?;
        if used > buf.len() {
            return None;
        }
        buf.truncate(used);
        let fmt_end = fmt_buf.iter().position(|&b| b == 0).unwrap_or(fmt_buf.len());
        let translator_name = String::from_utf8_lossy(&fmt_buf[..fmt_end]).into_owned();
        Some(DecodedImage {
            width: out_w,
            height: out_h,
            bgra: buf,
            translator_name,
        })
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = (path, clamped);
        None
    }
}

/// Reads native BFS MIME type (`BEOS:TYPE`) and up to 32 extended attributes.
pub fn read_mime_and_bfs_attrs(path: &Path) -> (Option<String>, Vec<(String, String)>) {
    #[cfg(target_os = "haiku")]
    {
        use std::ffi::CString;
        use std::os::raw::c_char;

        let Ok(c_path) = CString::new(path_to_cbytes(path)) else {
            return (None, Vec::new());
        };
        let mut mime_buf = [0u8; 256];
        let mut attrs_buf = vec![0u8; 8192];
        // SAFETY: buffers are valid and sized accurately.
        let rc = unsafe {
            sys::renku_ql_read_mime_and_attrs(
                c_path.as_ptr(),
                mime_buf.as_mut_ptr().cast::<c_char>(),
                mime_buf.len() as u32,
                attrs_buf.as_mut_ptr().cast::<c_char>(),
                attrs_buf.len() as u32,
            )
        };
        if rc != 0 {
            return (None, Vec::new());
        }
        let mime_end = mime_buf.iter().position(|&b| b == 0).unwrap_or(mime_buf.len());
        let mime_str = String::from_utf8_lossy(&mime_buf[..mime_end]).into_owned();
        let mime = if mime_str.is_empty() { None } else { Some(mime_str) };

        let attrs_end = attrs_buf.iter().position(|&b| b == 0).unwrap_or(attrs_buf.len());
        let raw_attrs = String::from_utf8_lossy(&attrs_buf[..attrs_end]);
        let attrs = parse_attr_lines(&raw_attrs);
        (mime, attrs)
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = path;
        (None, Vec::new())
    }
}

pub fn parse_attr_lines(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let (k, v) = line.split_once('\t')?;
            if k.is_empty() {
                None
            } else {
                Some((k.to_string(), v.to_string()))
            }
        })
        .collect()
}

/// RAII guard for the live Tracker IPC `BMessageFilter` on `be_app`.
pub struct TrackerIpcGuard {
    removed: bool,
}

impl TrackerIpcGuard {
    pub fn install() -> Self {
        #[cfg(target_os = "haiku")]
        // SAFETY: Installs the process-global Tracker IPC filter on the live `be_app`.
        unsafe {
            let _ = sys::renku_ql_ipc_install();
        }
        Self { removed: false }
    }

    /// Idempotently removes the native IPC filter and deletes the IPC semaphore
    /// so any blocked `wait_for_tracker_ipc` thread wakes and exits immediately.
    pub fn remove_now(&mut self) {
        if !self.removed {
            self.removed = true;
            #[cfg(target_os = "haiku")]
            // SAFETY: Safe to call once when tearing down the IPC filter.
            unsafe {
                sys::renku_ql_ipc_remove();
            }
        }
    }

    pub fn poll(&self) -> Option<TrackerIpcEvent> {
        #[cfg(target_os = "haiku")]
        {
            use std::os::raw::c_char;
            let mut kind: i32 = 0;
            let mut path_buf = [0u8; 4096];
            // SAFETY: pointers are valid stack buffers.
            let got = unsafe {
                sys::renku_ql_ipc_poll(
                    &mut kind,
                    path_buf.as_mut_ptr().cast::<c_char>(),
                    path_buf.len() as u32,
                )
            };
            if got != 0 {
                let end = path_buf.iter().position(|&b| b == 0).unwrap_or(path_buf.len());
                let path_str = String::from_utf8_lossy(&path_buf[..end]).into_owned();
                let path = if path_str.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(path_str))
                };
                return match kind {
                    1 => Some(TrackerIpcEvent::Toggle(path)),
                    2 => path.map(TrackerIpcEvent::UpdateSelection),
                    _ => None,
                };
            }
        }
        None
    }
}

impl Drop for TrackerIpcGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

/// Sleeps on the native Tracker IPC semaphore up to `timeout_ms` at 0% CPU.
/// Returns `1` when at least one IPC event is queued, `0` on timeout, or `-1`
/// once the IPC filter has been removed during shutdown.
pub fn wait_for_tracker_ipc(timeout_ms: u32) -> i32 {
    #[cfg(target_os = "haiku")]
    {
        // SAFETY: `renku_ql_ipc_wait` acquires the atomic `sIpcSem` with `B_RELATIVE_TIMEOUT`
        // and returns `-1` cleanly once `renku_ql_ipc_remove` has run.
        unsafe { sys::renku_ql_ipc_wait(timeout_ms) }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = timeout_ms;
        -1
    }
}

/// Selects `path` in an already-open Tracker window showing its parent directory
/// using native Haiku Tracker scripting (non-blocking, does not open new windows
/// or steal focus from Quick Look).
pub fn select_in_tracker(path: &Path) -> bool {
    #[cfg(target_os = "haiku")]
    {
        use std::ffi::CString;
        let Ok(c_path) = CString::new(path_to_cbytes(path)) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string for the duration of the call.
        unsafe { sys::renku_ql_select_in_tracker(c_path.as_ptr()) == 0 }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = path;
        false
    }
}

/// Native Haiku application descriptor returned by `BMimeType::GetSupportingApps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupportingApp {
    pub name: String,
    pub signature: String,
    pub app_path: PathBuf,
}

pub fn parse_supporting_apps(raw: &str) -> Vec<SupportingApp> {
    raw.lines()
        .filter_map(|line| {
            let mut cols = line.splitn(3, '\t');
            let name = cols.next()?.trim();
            let sig = cols.next()?.trim();
            let path = cols.next()?.trim();
            if name.is_empty() || sig.is_empty() || path.is_empty() {
                None
            } else {
                Some(SupportingApp {
                    name: name.to_string(),
                    signature: sig.to_string(),
                    app_path: PathBuf::from(path),
                })
            }
        })
        .collect()
}

/// Queries installed RenkuOS/Haiku apps capable of opening `path`.
pub fn list_supporting_apps(path: &Path) -> Vec<SupportingApp> {
    #[cfg(target_os = "haiku")]
    {
        use std::ffi::CString;
        use std::os::raw::c_char;

        let Ok(c_path) = CString::new(path_to_cbytes(path)) else {
            return Vec::new();
        };
        let mut buf = vec![0u8; 4096];
        // SAFETY: `c_path` is NUL-terminated and `buf` matches `out_cap`.
        let count = unsafe {
            sys::renku_ql_list_supporting_apps(
                c_path.as_ptr(),
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as u32,
            )
        };
        if count <= 0 {
            return Vec::new();
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let text = String::from_utf8_lossy(&buf[..end]);
        parse_supporting_apps(&text)
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = path;
        Vec::new()
    }
}

/// Launches `app_sig` to open `file_path` via Haiku's `BRoster`.
pub fn open_with_app(app_sig: &str, file_path: &Path) -> bool {
    #[cfg(target_os = "haiku")]
    {
        use std::ffi::CString;
        let (Ok(csig), Ok(cpath)) = (
            CString::new(app_sig.as_bytes()),
            CString::new(path_to_cbytes(file_path)),
        ) else {
            return false;
        };
        // SAFETY: both strings are valid NUL-terminated C strings.
        unsafe { sys::renku_ql_open_with_app(csig.as_ptr(), cpath.as_ptr()) == 0 }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = (app_sig, file_path);
        false
    }
}

/// Copies a decoded BGRA image to Haiku's `be_clipboard` (`be:bitmap` + `image/png`).
pub fn copy_image_to_clipboard(img: &DecodedImage) -> bool {
    let expected = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|n| n.checked_mul(4));
    if img.width == 0 || img.height == 0 || expected.is_none_or(|n| img.bgra.len() < n) {
        return false;
    }
    #[cfg(target_os = "haiku")]
    {
        // SAFETY: `img.bgra` holds at least `width * height * 4` valid bytes.
        unsafe { sys::renku_ql_copy_image_bgra(img.bgra.as_ptr(), img.width, img.height) == 0 }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        false
    }
}

/// Suppresses delayed Tracker `'qlup'` selection echoes triggered by Quick Look's
/// own `select_in_tracker()` calls (preventing rapid Up/Down stepping from bouncing back).
#[derive(Default)]
pub struct TrackerSelectionEchoFilter {
    pending: std::collections::VecDeque<(PathBuf, std::time::Instant)>,
}

impl TrackerSelectionEchoFilter {
    const ECHO_TTL: std::time::Duration = std::time::Duration::from_millis(600);
    const MAX_PENDING: usize = 16;

    pub fn record(&mut self, path: &Path) {
        self.record_at(path, std::time::Instant::now());
    }

    pub fn consume_if_echo(&mut self, path: &Path) -> bool {
        self.consume_if_echo_at(path, std::time::Instant::now())
    }

    pub fn record_at(&mut self, path: &Path, now: std::time::Instant) {
        self.prune(now);
        if self.pending.len() >= Self::MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back((path.to_path_buf(), now));
    }

    pub fn consume_if_echo_at(&mut self, path: &Path, now: std::time::Instant) -> bool {
        self.prune(now);
        if let Some(idx) = self.pending.iter().position(|(p, _)| p == path) {
            self.pending.remove(idx);
            true
        } else {
            false
        }
    }

    fn prune(&mut self, now: std::time::Instant) {
        while let Some((_, ts)) = self.pending.front() {
            if now.saturating_duration_since(*ts) > Self::ECHO_TTL {
                self.pending.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn parses_bfs_attribute_lines_cleanly() {
        let raw = "BEOS:TYPE\ttext/plain\nMETA:author\tRenku\nMALFORMED\n";
        let attrs = parse_attr_lines(raw);
        assert_eq!(
            attrs,
            vec![
                ("BEOS:TYPE".to_string(), "text/plain".to_string()),
                ("META:author".to_string(), "Renku".to_string()),
            ]
        );
    }

    #[test]
    fn parses_supporting_apps_lines_and_validates_image_copy_bounds() {
        let raw = "ShowImage\tapplication/x-vnd.Haiku-ShowImage\t/boot/system/apps/ShowImage\n\
                   WebPositive\tapplication/x-vnd.Haiku-WebPositive\t/boot/system/apps/WebPositive\n\
                   BADLINE\n";
        let apps = parse_supporting_apps(raw);
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].name, "ShowImage");
        assert_eq!(apps[0].signature, "application/x-vnd.Haiku-ShowImage");
        assert_eq!(apps[1].app_path, PathBuf::from("/boot/system/apps/WebPositive"));

        let bad_img = DecodedImage {
            width: 10,
            height: 10,
            bgra: vec![0; 4],
            translator_name: String::new(),
        };
        assert!(!copy_image_to_clipboard(&bad_img));
    }

    #[test]
    fn suppresses_rapid_self_echoes_without_blocking_external_or_later_selections() {
        let mut filter = TrackerSelectionEchoFilter::default();
        let t0 = Instant::now();
        let b = Path::new("/boot/home/Desktop/QuickLook Test/02.png");
        let c = Path::new("/boot/home/Desktop/QuickLook Test/03.gif");
        let d = Path::new("/boot/home/Desktop/QuickLook Test/04.webp");

        // User rapidly presses Down twice: A -> B -> C
        filter.record_at(b, t0);
        filter.record_at(c, t0 + Duration::from_millis(20));

        // Delayed echo for B arrives while Quick Look is already on C -> must be suppressed
        assert!(filter.consume_if_echo_at(b, t0 + Duration::from_millis(40)));
        // Echo for C arrives -> suppressed once
        assert!(filter.consume_if_echo_at(c, t0 + Duration::from_millis(60)));
        // Genuine external click on D -> never suppressed
        assert!(!filter.consume_if_echo_at(d, t0 + Duration::from_millis(80)));
        // Selecting B again manually after echo was consumed -> NOT suppressed
        assert!(!filter.consume_if_echo_at(b, t0 + Duration::from_millis(100)));

        // Expired echo (after 1s TTL) -> NOT suppressed
        filter.record_at(d, t0 + Duration::from_secs(1));
        assert!(!filter.consume_if_echo_at(d, t0 + Duration::from_secs(3)));
    }
}
