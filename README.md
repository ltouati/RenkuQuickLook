# RenkuQuickLook

[![CI](https://github.com/ltouati/RenkuQuickLook/actions/workflows/ci.yml/badge.svg)](https://github.com/ltouati/RenkuQuickLook/actions/workflows/ci.yml)

Select any file in RenkuOS Tracker and press `Space` to preview it immediately — without launching another app.

![RenkuQuickLook previewing an image in Tracker](docs/screenshots/quicklook-image.png)

| Formatted Markdown (French) | CSV Spreadsheet Table |
| :---: | :---: |
| ![Formatted Markdown preview localized in French](docs/screenshots/quicklook-markdown-fr.png) | ![CSV table preview with column headers](docs/screenshots/quicklook-csv.png) |

![Inline audio player with transport controls and volume slider](docs/screenshots/quicklook-audio.png)

## What it does

- **Instant Spacebar preview for 50+ formats:** View photos and images (PNG, JPEG, WebP, AVIF, JXL, HEIC/HEIF, TIFF, BMP, PSD, RAW/DNG, ICO, HVIF, animated GIF/WebP), multi-page PDFs, Markdown, 150+ code languages, CSV/TSV tables, SVG/SVGZ vectors, TrueType/OpenType fonts, audio/video, and folder summaries.
- **Crisp Markdown & source toggles:** Renders formatted headings, lists, code blocks, and clean vector task checkboxes, with a one-click **Preview / Source** toggle for Markdown, CSV, and SVG.
- **Fast photo decode & pan/zoom:** Uses fast JPEG decoding with smooth downscaling, `50%`–`400%` zoom, drag-to-pan, and borderless fullscreen.
- **Inline audio & video controls:** Play/pause, ±15 s skip, timeline and volume scrubbers, mute, and `0.5×`–`2×` playback speed right inside the preview window.
- **Seamless Tracker & Spotlight integration:** Flip through folder files with `↑` / `↓` in sync with Tracker, open in the default app or **Open With…**, or pop out from [RenkuSpotLight](https://github.com/ltouati/RenkuSpotLight) with `Shift+Space`.
- **HiDPI-ready, 0 Hz idle & 5 locales:** Scales cleanly across 18 pt–2× HiDPI displays, uses 0% CPU when idle, adapts to Light/Dark themes, and ships in English, French, German, Spanish, and Japanese.

## Quick Start

1. **Install** the latest `.hpkg` from [GitHub Releases](https://github.com/ltouati/RenkuQuickLook/releases):
   ```bash
   pkgman install -y renku_quicklook-<version>-1-x86_64.hpkg
   ```
2. **Select any file in Tracker** and press **`Space`** to preview it — press `Space` or `Esc` to close. You can also launch `renku-quicklook <file>` from Terminal.

### Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Space` / `Esc` | Close Quick Look (`Esc` exits Fullscreen first) |
| `↑` / `↓` | Previous / next file in folder (syncs Tracker selection) |
| `←` / `→` | Previous / next PDF page, or ±15 s media seek |
| `PageUp` / `PageDown` / `Home` / `End` | Page or scroll through documents |
| `K` or `P` / `M` | Play / Pause and Mute audio or video |
| `+` / `-` / `0` or `Alt+Scroll` | Zoom in / zoom out / reset fit (drag to pan) |
| `F` or `Alt+Enter` | Toggle Fullscreen |
| `Alt+C` / `Ctrl+C` | Copy current image, text, or path |
| `Enter` | Open with default application (or click `▾` for **Open With…**) |

<details>
<summary><strong>Command-Line Options</strong></summary>

The package installs `/boot/system/apps/QuickLook` with CLI symlink `/boot/system/bin/renku-quicklook`.

```bash
renku-quicklook [options] <path>
```

| Option | Description |
| :--- | :--- |
| `--page <N>` | Initial PDF page (1-indexed) |
| `--locale <locale>` | Override UI locale (e.g. `fr_FR.UTF-8`, `de_DE.UTF-8`) |
| `--inspect` | Inspect preview provider output for each given path |
| `--headless-frames <N>` | Render `N` frames headlessly for GPU verification |
| `-h`, `--help` | Show help message |

</details>

<details>
<summary><strong>Building from Source</strong></summary>

```bash
# Host unit tests & Clippy
cargo test --target x86_64-unknown-linux-gnu
cargo clippy --target x86_64-unknown-linux-gnu --all-targets -- -D warnings

# Cross-compile for RenkuOS x86_64
cargo build -Z build-std=std,panic_unwind --release --target x86_64-unknown-haiku

# Package dist/renku_quicklook-<version>-1-x86_64.hpkg
./scripts/build-hpkg.sh
```

</details>

<details>
<summary><strong>Architecture, Embedding & Privacy/Security</strong></summary>

- **Async pipeline & zero idle CPU:** Built in Rust on GPUI (`renku-gpui`), `renku-kit` (`fast_image` JPEG decode & SIMD downscaling), and focused C++ bridges (`BTranslationRoster`, BFS attributes, Media Kit, and Tracker `'qltg'`/`'qlup'` IPC). A single coalescing background worker with `AtomicBool` cancellation and a 32 MiB LRU prefetch cache keeps idle CPU at 0 Hz.
- **Bounded, local-only reads:** Enforces strict size caps (64 KiB text, 64 MiB PDF, 500-entry folders), never executes previewed content, and makes zero network requests.
- **Reusable embed crate:** Exported via `renku_quicklook::embed` (`render_embedded_document`, `render_metadata_view`, `render_loading_stage`) and used directly inside [RenkuSpotLight](https://github.com/ltouati/RenkuSpotLight).
- **Key modules:** `src/providers.rs`, `src/loader.rs`, `src/pdf.rs`, `src/svg.rs`, `src/font_preview.rs`, `src/table.rs`, `src/markdown.rs`, `src/syntax.rs`, `src/animated.rs`, `src/media_ui.rs`, `src/embed.rs`, `src/ui.rs`, `cpp/quicklook_bridge.cpp`, `cpp/media_bridge.cpp`, and `data/catalogs/*.catkeys`.

</details>

## License

MIT — see [LICENSE](LICENSE).
