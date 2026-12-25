# RenkuQuickLook

Fast `Space`-bar Quick Look file previewer for **RenkuOS Tracker**, built in Rust with **GPUI (`gpui.rs`)** and [`ltouati/renku-gpui`](https://github.com/ltouati/renku-gpui) (`renku-kit` + Blade/Vulkan).

## Features
- **Pluggable `QuickLookProvider` Pipeline (bounded, cancellation-safe):**
  - **Images & RAW/HEIC/JXL/HVIF:** Decodes any format installed in Haiku's `BTranslationRoster` (20+ translators across all `BBitmap` color spaces including `B_RGB24` AVIF and `B_RGB24_BIG` RAW/DNG), plus a built-in pure-Rust **HEIC/HEIF** decoder (`heif-oxide` + `rust_h265`, handling iPhone grid tiles, orientation, and Display P3 → sRGB) with automatic downscaling (`<= 1024 px`) and smooth zoom (`50%`–`400%`).
  - **PDF Documents (`hayro`):** Pure-Rust CPU PDF rasterizer (zero C/C++ dependencies, embedded standard-14 fonts and CJK CMaps) with bounded 64 MiB reads, active-document & 4-page LRU caching, `Page X of N` navigation (`Left`/`Right`, `PageUp`/`PageDown`, `Home`/`End`, or toolbar `<`/`>`), zoom (`50%`–`400%`) with vertical scrolling, and graceful fallback for encrypted or malformed PDFs.
  - **Formatted Markdown (`pulldown-cmark` + `syntect`):** Renders CommonMark + GFM natively (headings, bold/italic/strikethrough/links, inline code pills, nested bullet/numbered/task lists, blockquotes, GFM tables, horizontal rules, and syntax-highlighted fenced code blocks) with a toolbar **Source / Preview** toggle.
  - **Plain Text & Source Code:** Pure-Rust stateful syntax highlighting powered by **`syntect` + `two-face`** (`fancy-regex`, 150+ languages including Rust, C/C++, Zig, Go, Python, TypeScript, SQL, TOML, YAML, Dockerfile, Diff, plus RenkuOS `.rdef`/`.recipe` aliases & shebang detection), rendered in `Noto Sans Mono` with `OneHalfLight` / `OneHalfDark` live theme switching, a strict **64 KiB / 400-line** read cap, and a binary NUL-byte guard.
  - **Audio / Video:** Pure-Rust MP4/WAV container header inspection + one-click **Play** action.
  - **Folders & Unknown Binaries:** Bounded directory scan (up to 500 items), MIME type, permissions, modified timestamp, and native **BFS extended attributes** (`BNode` / `BNodeInfo`).
- **Authentic RenkuOS Interface Kit UI (`renku-kit`):**
  - Centered `840×580` native Haiku titled window, `52px` toolbar with HVIF icon, zoom buttons, `BButton::MakeDefault` **Open** button, `BScrollView` + interactive `BScrollBar`, bottom status bar, and live `B_COLORS_UPDATED` Light/Dark theme switching.
- **Tracker Live IPC (`application/x-vnd.RenkuOS-QuickLook`):**
  - `B_SINGLE_LAUNCH | B_BACKGROUND_APP` resource flags keep Quick Look out of Deskbar while routing Tracker `Space` (`'qltg'`) toggles, arrow-key selection updates (`'qlup'` / `B_REFS_RECEIVED`), and CLI relaunches (`B_ARGV_RECEIVED`) live through a `BMessageFilter` on `be_app`. Stepping with `Up`/`Down` inside Quick Look also syncs and scrolls the selection in the underlying open Tracker window via native Tracker scripting (`B_GET_PROPERTY` `"Folder"` → `B_SET_PROPERTY` `"Selection"` of `"Poses"`).
- **Full Localization (`.catkeys`):** `en`, `fr`, `de`, `es`, `ja`.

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
