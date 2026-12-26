# RenkuQuickLook

**Select any file in RenkuOS Tracker and press `Space` to preview it instantly — images, PDFs, Markdown, code, tables, fonts, audio, and video.**

![RenkuQuickLook — High-Resolution Image Preview](docs/screenshots/quicklook-image.png)

## Quick Start

1. **Install the package** on RenkuOS:
   ```bash
   cp renku_quicklook-0.1.0-1-x86_64.hpkg /boot/system/packages/
   ```
2. **Select a file in Tracker** and press **`Space`** to preview it — press `↑` / `↓` to flip through files, or `Space` / `Esc` to close.

> You can also open any file directly from Terminal (`renku-quicklook <file>`) or press `Shift+Space` inside [RenkuSpotLight](https://github.com/ltouati/RenkuSpotLight).

---

## Supported Formats

| Category | Formats & Capabilities |
| :--- | :--- |
| **Images & Photos** | PNG, JPEG, WebP, AVIF, JXL, TIFF, BMP, PSD, RAW/DNG, ICO, HVIF, **HEIC/HEIF**, and **animated GIF/WebP** with pan & zoom (`50%`–`400%`) |
| **PDF Documents** | Multi-page viewing (`Page X of N`), crisp zoom-adaptive rendering, and instant page flipping |
| **Markdown & Code** | Formatted CommonMark/GFM Markdown (with **Preview / Source** toggle) and syntax highlighting for **150+ languages** in Light & Dark modes |
| **Spreadsheets** | CSV & TSV table view with sticky headers, right-aligned numbers, and **Preview / Source** toggle |
| **Vectors & Fonts** | SVG / SVGZ graphics (with **Preview / Source** toggle) and live TrueType / OpenType (`.ttf` / `.otf`) specimen waterfalls |
| **Audio & Video** | Inline playback with cover art, play/pause, ±15 s skip, timeline & volume scrubbers, mute, and `0.5×`–`2×` speed |
| **Folders & Files** | Directory contents overview and scrollable, human-friendly file attributes (including People contacts, Mail, and Media tags) |

---

## Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Space` / `Esc` | Close Quick Look (`Esc` exits Fullscreen first) |
| `↑` / `↓` | Previous / next file in folder (syncs Tracker selection) |
| `←` / `→` | Previous / next PDF page, or ±15 s media seek |
| `K` or `P` / `M` | Play / Pause and Mute audio or video |
| `+` / `-` / `0` or `Alt+Scroll` | Zoom in, zoom out, reset fit (drag to pan) |
| `F` or `Alt+Enter` | Toggle borderless Fullscreen |
| `Alt+C` / `Ctrl+C` | Copy current image, text, or path to clipboard |
| `Enter` | Open with default application (or use the `Open ▾` menu for **Open With…**) |

---

## Screenshots

| Multi-Page PDF | Formatted Markdown & Source Toggle |
| :---: | :---: |
| ![Multi-Page PDF Preview](docs/screenshots/quicklook-pdf.png) | ![Formatted Markdown Preview](docs/screenshots/quicklook-markdown.png) |

| Syntax-Highlighted Code (Dark Mode) | CSV / TSV Spreadsheet Table |
| :---: | :---: |
| ![Syntax-Highlighted Rust in Dark Mode](docs/screenshots/quicklook-code-dark.png) | ![CSV Table Preview](docs/screenshots/quicklook-table-csv.png) |

![TrueType Font Specimen](docs/screenshots/quicklook-font.png)
*Live TrueType / OpenType font specimen waterfall adapting automatically to Light & Dark themes.*

---

## Highlights

- **Fast & whisper-quiet:** Decodes asynchronously in the background with an anti-flicker loading bar, silently prefetches adjacent files and PDF pages (32 MiB cap), and drops to **0.0% idle CPU** when resting.
- **Native RenkuOS feel:** Authentic Haiku window chrome, live Light/Dark theme switching, native **Open With…** app picker with HVIF icons, seamless Tracker integration, and full localization in 5 languages (`en`, `fr`, `de`, `es`, `ja`).

---

## Developer

Built in Rust with **GPUI (`gpui.rs`)** and [`ltouati/renku-gpui`](https://github.com/ltouati/renku-gpui) (`renku-kit` + Blade/Vulkan), plus native C++ shims for `BTranslationRoster`, BFS attributes, Media Kit playback, and Tracker IPC.

### Architecture & Key Paths

| Path | Responsibility |
| :--- | :--- |
| `src/providers.rs`, `src/loader.rs` | `QuickLookProvider` pipeline, single-worker coalescing async loader, 32 MiB LRU idle prefetch cache |
| `src/pdf.rs`, `src/svg.rs`, `src/font_preview.rs`, `src/table.rs`, `src/markdown.rs`, `src/syntax.rs`, `src/animated.rs` | Pure-Rust decoders & renderers (`hayro`, `resvg`, `ttf-parser`/`fontdue`, RFC 4180 CSV, `pulldown-cmark`, `syntect`+`two-face`, `heif-oxide`) |
| `src/embed.rs` | Reusable GPUI preview widgets (`render_embedded_document`, `render_metadata_view`, `render_loading_stage`) exported for embedded surfaces like [RenkuSpotLight](https://github.com/ltouati/RenkuSpotLight) |
| `src/ui.rs` | Standalone `940×620` GPUI viewer with pan/zoom, native fullscreen, clipboard copy, and `Open With…` menu |
| `cpp/quicklook_bridge.cpp`, `cpp/media_bridge.cpp` | Haiku `BTranslationRoster`, `BNode`/`BNodeInfo`, `BMimeType::GetSupportingApps`, `BMediaFile`/`BSoundPlayer`, and Tracker `'qltg'`/`'qlup'` IPC |
| `data/catalogs/*.catkeys` | Localization catalogs (`en`, `fr`, `de`, `es`, `ja`) |

### Build, Test & Package

```bash
# 1. Host unit tests & Clippy
cargo test --target x86_64-unknown-linux-gnu
cargo clippy --target x86_64-unknown-linux-gnu --all-targets -- -D warnings

# 2. Cross-compile for RenkuOS (x86_64-unknown-haiku)
#    Requires RenkuOS x86_64 sysroot + nightly-2026-11-03 (rust-src)
cargo build -Z build-std=std,panic_unwind --release --target x86_64-unknown-haiku

# 3. Package into dist/renku_quicklook-0.1.0-1-x86_64.hpkg
./scripts/build-hpkg.sh
```

<details>
<summary><strong>Embedding Quick Look in Another GPUI App</strong></summary>

Add `renku-quicklook` as a library dependency and render `PreviewDocument` values directly with `renku_quicklook::embed::render_embedded_document`:

```rust
use renku_quicklook::embed::{EmbedRenderCtx, render_embedded_document};
use renku_quicklook::providers::QuickLookEngine;
```

- Runs with `B_SINGLE_LAUNCH | B_BACKGROUND_APP` (hidden from Deskbar) and handles Tracker `Space` (`'qltg'`), selection updates (`'qlup'` / `B_REFS_RECEIVED`), and CLI relaunches (`B_ARGV_RECEIVED`).
- Enforces bounded reads (64 KiB text, 64 MiB PDF, 500-entry folders) and immediate `AtomicBool` cancellation on navigation.

</details>

---

## License

MIT — see [LICENSE](LICENSE).
