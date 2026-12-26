# RenkuQuickLook

Fast `Space`-bar Quick Look file previewer for **RenkuOS Tracker**, built in Rust with **GPUI (`gpui.rs`)** and [`ltouati/renku-gpui`](https://github.com/ltouati/renku-gpui) (`renku-kit` + Blade/Vulkan).

![RenkuQuickLook — High-Resolution Image Preview](docs/screenshots/quicklook-image.png)

## Screenshots

| Multi-Page PDF (`hayro`) | Formatted Markdown + Source Toggle |
| :---: | :---: |
| ![Multi-Page PDF Preview](docs/screenshots/quicklook-pdf.png) | ![Formatted Markdown Preview](docs/screenshots/quicklook-markdown.png) |

| Syntax-Highlighted Code (Dark Mode) | CSV / TSV Spreadsheet Table |
| :---: | :---: |
| ![Syntax-Highlighted Rust in Dark Mode](docs/screenshots/quicklook-code-dark.png) | ![CSV Table Preview](docs/screenshots/quicklook-table-csv.png) |

| TrueType / OpenType Font Specimen |
| :---: |
| ![TrueType Font Specimen](docs/screenshots/quicklook-font.png) |

## Features
- **Pluggable `QuickLookProvider` Pipeline (bounded, cancellation-safe, async):**
  - **Images, Animated GIF/WebP & RAW/HEIC/JXL/HVIF:** Decodes any format installed in Haiku's `BTranslationRoster` (20+ translators across all `BBitmap` color spaces including `B_RGB24` AVIF and `B_RGB24_BIG` RAW/DNG), native frame-by-frame **animated GIF/WebP** playback (with browser-standard delay normalization and zero atlas leaks), plus a built-in pure-Rust **HEIC/HEIF** decoder (`heif-oxide` + `rust_h265`, handling iPhone grid tiles, orientation, and Display P3 → sRGB).
  - **Vector Graphics (`resvg`):** Pure-Rust **SVG / SVGZ** rasterization with system Noto font resolution (`/boot/system/data/fonts/ttfonts`) and a **Preview / Source** XML toggle.
  - **Font Specimens (`ttf-parser` + `fontdue`):** Live **TrueType / OpenType** (`.ttf` / `.otf`) typographic specimen sheets (family, weight, glyph count, character showcase, and multi-size pangram waterfall) adapting automatically to Light & Dark themes.
  - **CSV & TSV Tables:** RFC 4180 streaming table previewer with sticky header, row gutter, alternating stripes, right-aligned numeric columns, and **Preview / Source** toggle.
  - **PDF Documents (`hayro`):** Pure-Rust CPU PDF rasterizer (embedded standard-14 fonts and CJK CMaps) with bounded 64 MiB reads, `Page X of N` navigation (`Left`/`Right`, `PageUp`/`PageDown`, `Home`/`End`, or `<`/`>`), zoom-adaptive crisp re-rasterization (`1400 / 1700 / 1950 px`, strictly under `RenkuAtlas`'s 2048 px cap), and graceful fallback for encrypted or malformed PDFs.
  - **Formatted Markdown (`pulldown-cmark` + `syntect`):** Renders CommonMark + GFM natively (headings, inline code pills, nested lists, blockquotes, tables, rules, syntax-highlighted code blocks) with a **Preview / Source** toggle.
  - **Plain Text & Source Code:** Stateful syntax highlighting powered by **`syntect` + `two-face`** (150+ languages, RenkuOS `.rdef`/`.recipe` aliases & shebang detection), `Noto Sans Mono`, live `OneHalfLight` / `OneHalfDark` theme switching, strict **64 KiB / 400-line** cap, and binary NUL-byte guard.
  - **Inline Audio & Video Playback (Haiku Media Kit):** Native `BMediaFile` + `BSoundPlayer` audio playback (with embedded ID3v2 / Media Kit cover art) and real-time video stage with floating play/pause, ±15 s skip, interactive timeline & volume scrubbers, mute (`M`), and speed cycling (`0.5×`–`2×`).
  - **Folders & Unknown Binaries:** Bounded directory scan (up to 500 items), MIME type, permissions, modified timestamp, and native **BFS extended attributes** (`BNode` / `BNodeInfo`).
- **Interactive Viewing, Actions & Smooth Performance:**
  - **Async Background Decode & Idle Prefetch:** Single-worker coalescing loader with immediate `AtomicBool` cancellation, smooth Haiku recessed indeterminate loading bar after a 60 ms anti-flicker grace delay, and a **32 MiB byte-bounded LRU idle prefetch cache** that silently pre-renders `PDF page ± 1` and adjacent static siblings (≤ 16 MiB, never touching live audio/video sessions) for `< 1 ms` flips at **0.0% idle CPU**.
  - **Pan, Zoom & Native Fullscreen:** Clamped X/Y drag-to-pan, `Alt/Ctrl+Scroll` wheel zoom (`50%`–`400%`), `0` fit reset, and native borderless fullscreen (`F` / `Alt+Enter` / toolbar button, with `Esc` restoring windowed mode before quitting).
  - **Copy & Open With…:** One-click `Copy` (`Alt+C` / `Ctrl+C`, with `Copied` confirmation) writes `be:bitmap` + `image/png` (via `BTranslatorRoster`) or UTF-8 text/TSV to `be_clipboard`. The split `Open` + chevron popup queries `BMimeType::GetSupportingApps` and lists native Haiku apps with 16 px HVIF icons.
- **Authentic RenkuOS Interface Kit UI (`renku-kit`):**
  - Centered `940×620` native Haiku titled window, compact pixel-accurate bevel controls, `BButton::MakeDefault` **Open** button, `BScrollBar`, concise bottom status bar, and live `B_COLORS_UPDATED` Light/Dark theme switching.
- **Tracker Live IPC (`application/x-vnd.RenkuOS-QuickLook`):**
  - `B_SINGLE_LAUNCH | B_BACKGROUND_APP` resource flags keep Quick Look out of Deskbar while routing Tracker `Space` (`'qltg'`) toggles, arrow-key selection updates (`'qlup'` / `B_REFS_RECEIVED`), and CLI relaunches (`B_ARGV_RECEIVED`) live via a `BMessageFilter` on `be_app`. Stepping with `Up`/`Down` syncs the selection in the underlying Tracker window.
- **Full Localization (`.catkeys`):** `en`, `fr`, `de`, `es`, `ja`.

## Keyboard Shortcuts
- `Space` / `Esc`: Close Quick Look (`Esc` exits Fullscreen first)
- `Up` / `Down`: Previous / next sibling file (syncs Tracker selection)
- `Left` / `Right`: Previous / next PDF page, or ±15 s media seek
- `K` / `P`, `M`: Play/Pause and Mute audio/video
- `+` / `-` / `0` or `Alt/Ctrl+Scroll`: Zoom in, zoom out, reset to 100% (drag to pan)
- `F` / `Alt+Enter`: Toggle native Fullscreen
- `Alt+C` / `Ctrl+C`: Copy current image, text, or path to `be_clipboard`
- `Enter`: Open with default application

## Building & Packaging
```bash
# Host unit tests & Clippy
cargo test --target x86_64-unknown-linux-gnu
cargo clippy --target x86_64-unknown-linux-gnu --all-targets -- -D warnings

# Cross-compile for RenkuOS x86_64 and build .hpkg
cargo build -Z build-std=std,panic_unwind --release --target x86_64-unknown-haiku
./scripts/build-hpkg.sh
```

## License
MIT — see [LICENSE](LICENSE).
