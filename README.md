# RenkuQuickLook

Fast `Space`-bar Quick Look file previewer for **RenkuOS Tracker**, built in Rust with **GPUI (`gpui.rs`)** and [`ltouati/renku-gpui`](https://github.com/ltouati/renku-gpui) (`renku-kit` + Blade/Vulkan).

## Features
- **Pluggable `QuickLookProvider` Pipeline (bounded, cancellation-safe):**
  - **Images & RAW/HEIC/JXL/HVIF:** Decodes any format installed in Haiku's `BTranslationRoster` (20+ translators) with automatic downscaling (`<= 1024 px`) and smooth zoom (`50%`–`400%`).
  - **PDF Documents:** Safe page-count inspection, `Page X of N` navigation (`Left`/`Right`), and page rasterization when a PDF translator is installed.
  - **Plain Text, Source Code & Markdown:** Lightweight theme-aware syntax highlighting (Rust, C/C++, Python, Shell, JSON, TOML, Markdown) with a strict **64 KiB** read cap and binary NUL-byte guard so multi-GB or corrupt files never OOM.
  - **Audio / Video:** Pure-Rust MP4/WAV container header inspection + one-click **Play** action.
  - **Folders & Unknown Binaries:** Bounded directory scan (up to 500 items), MIME type, permissions, modified timestamp, and native **BFS extended attributes** (`BNode` / `BNodeInfo`).
- **Authentic RenkuOS Interface Kit UI (`renku-kit`):**
  - Centered `780×480` native Haiku titled window, `44px` toolbar with HVIF icon, zoom buttons, `BButton::MakeDefault` **Open** button, `BScrollView` + interactive `BScrollBar`, bottom status bar, and live `B_COLORS_UPDATED` Light/Dark theme switching.
- **Tracker Live IPC (`application/x-vnd.RenkuOS-QuickLook`):**
  - `B_SINGLE_LAUNCH | B_BACKGROUND_APP` resource flags keep Quick Look out of Deskbar while routing Tracker `Space` (`'qltg'`) toggles and arrow-key selection updates (`'qlup'` / `B_REFS_RECEIVED`) live through a `BMessageFilter` on `be_app`.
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
