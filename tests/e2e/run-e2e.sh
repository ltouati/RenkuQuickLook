#!/bin/bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Deep QEMU E2E test for RenkuQuickLook:
#   1. Full 11-provider --inspect matrix (IMAGE, ANIM 2-frame GIF, SVG, TABLE CSV,
#      2-page PDF, TEXT .rs, MARKDOWN, MEDIA PCM WAV, FONT .ttf, FOLDER, METADATA
#      binary + BFS xattrs via addattr)
#   2. Deterministic --headless-frames render smoke across PDF (--page 2), SVG, CSV, WAV, TTF
#   3. Live single-instance Tracker IPC:
#      - Launch on readme.md -> verify window title via `hey`
#      - `hey qlup` live-switches to data.csv (same PID, title updates!)
#      - `hey qltg` live-switches to sample.svg (same PID, title updates!)
#      - `hey qltg` on same path toggles QuickLook closed cleanly!
#   4. Clipboard copy via native B_COPY (`hey let View 0 of Window 0 do COPY`) verified via `clipboard -p`

set -euo pipefail

echo "=== [RenkuQuickLook E2E] Starting ==="
test -x /boot/system/apps/QuickLook
/boot/system/apps/QuickLook --help

FIX="/tmp/ql_e2e"
rm -rf "$FIX" && mkdir -p "$FIX/subdir"

# 1. Generate all 11 provider fixture types using pure Haiku/POSIX tools (no Python needed)
# 1a. Markdown
cat > "$FIX/readme.md" <<'EOF'
# RenkuOS QuickLook E2E

- Instant Spacebar preview
- Native HVIF icon and document inspection
EOF

# 1b. Rust source (syntax-highlighted TEXT)
cat > "$FIX/sample.rs" <<'EOF'
// SPDX-License-Identifier: MIT
pub fn answer() -> u32 {
    42
}
EOF

# 1c. CSV (TABLE)
cat > "$FIX/data.csv" <<'EOF'
App,Language,Status
QuickLook,Rust,Ready
Capture,Rust,Ready
Notes,Rust,Ready
EOF

# 1d. SVG
cat > "$FIX/sample.svg" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128">
  <rect width="128" height="128" fill="#336698"/>
  <circle cx="64" cy="64" r="40" fill="#ffcb00"/>
</svg>
EOF

# 1e. PNG (real screenshot)
screenshot -s "$FIX/sample.png" >/dev/null 2>&1 || true
test -s "$FIX/sample.png"

# 1f. 2-frame animated GIF89a (minimal valid 2x2 2-frame looping GIF)
printf 'R0lGODlhAgACAPIAAAD/AP///wAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQBCgACACwAAAAAAgACAAIDAhgFADsAACH5BAEKAAIALAAAAAACAAIAAgMCGAUAOw==' \
  | base64 -d > "$FIX/anim.gif"

# 1g. 2-page PDF
cat > "$FIX/multi.pdf" <<'EOF'
%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj
xref
0 5
0000000000 65535 f 
0000000009 00000 n 
0000000058 00000 n 
0000000121 00000 n 
0000000191 00000 n 
trailer << /Size 5 /Root 1 0 R >>
startxref
261
%%EOF
EOF

# 1h. Minimal 44-byte + 160-byte valid PCM WAV (8kHz mono 16-bit, 10ms)
printf 'UklGRsgAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YaQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==' \
  | base64 -d > "$FIX/beep.wav"

# 1i. Folder fixture
printf 'nested item\n' > "$FIX/subdir/item.txt"

# 1j. Binary fixture with BFS extended attributes (METADATA)
printf '\x00\x01\x02\x03BINARY_BLOB\x00\xff' > "$FIX/blob.bin"
addattr -t string META:author "RenkuOS" "$FIX/blob.bin" || true

# 1k. Real system TrueType font (FONT)
SYS_FONT="$(ls /boot/system/data/fonts/ttfonts/*.ttf 2>/dev/null | head -n 1 || true)"

mimeset -f "$FIX"/* >/dev/null 2>&1 || true

# 2. Comprehensive --inspect provider matrix
INSPECT_ARGS=(
  "$FIX/sample.png"
  "$FIX/anim.gif"
  "$FIX/sample.svg"
  "$FIX/data.csv"
  "$FIX/multi.pdf"
  "$FIX/sample.rs"
  "$FIX/readme.md"
  "$FIX/beep.wav"
  "$FIX/subdir"
  "$FIX/blob.bin"
)
[ -n "$SYS_FONT" ] && INSPECT_ARGS+=("$SYS_FONT")

INSPECT_OUT="$(/boot/system/apps/QuickLook --inspect "${INSPECT_ARGS[@]}")"
echo "$INSPECT_OUT"
echo "$INSPECT_OUT" | grep -q "IMAGE"
echo "$INSPECT_OUT" | grep -q "ANIM"
echo "$INSPECT_OUT" | grep -q "SVG"
echo "$INSPECT_OUT" | grep -q "TABLE"
echo "$INSPECT_OUT" | grep -q "PDF"
echo "$INSPECT_OUT" | grep -q "TEXT"
echo "$INSPECT_OUT" | grep -q "MARKDOWN"
echo "$INSPECT_OUT" | grep -q "MEDIA"
echo "$INSPECT_OUT" | grep -q "FOLDER"
echo "$INSPECT_OUT" | grep -q "METADATA"
[ -n "$SYS_FONT" ] && echo "$INSPECT_OUT" | grep -q "FONT"
echo "All QuickLook providers verified via --inspect"

# 3. Deterministic --headless-frames render smoke (multi-page PDF --page 2, SVG, CSV, WAV, TTF)
/boot/system/apps/QuickLook --headless-frames 2 --page 2 "$FIX/multi.pdf"
/boot/system/apps/QuickLook --headless-frames 2 "$FIX/sample.svg"
/boot/system/apps/QuickLook --headless-frames 2 "$FIX/data.csv"
/boot/system/apps/QuickLook --headless-frames 2 "$FIX/beep.wav"
[ -n "$SYS_FONT" ] && /boot/system/apps/QuickLook --headless-frames 2 "$SYS_FONT"
echo "Headless frame rendering passed across PDF/SVG/CSV/WAV/TTF"

# 4. Live single-instance Tracker IPC (qlup switch, qltg switch, B_COPY clipboard, qltg toggle-close)
SIG="application/x-vnd.RenkuOS-QuickLook"
/boot/system/apps/QuickLook --locale fr "$FIX/readme.md" < /dev/null > /tmp/ql_ipc.log 2>&1 &
QL_PID=$!
e2e_wait_proc "apps/QuickLook" 15
sleep 2

T1="$(hey -o "$SIG" get Title of Window 0 2>/dev/null | tr -d '\r\n' || true)"
echo "Window title 1: $T1"
echo "$T1" | grep -q "readme.md"
e2e_screenshot quicklook_md_fr

# 4a. Clipboard copy via native B_COPY
clipboard -c >/dev/null 2>&1 || true
hey "$SIG" let View 0 of Window 0 do COPY >/dev/null 2>&1 || true
sleep 0.5
CLIP_TXT="$(clipboard -p 2>/dev/null || true)"
echo "Clipboard text after B_COPY: $CLIP_TXT"
echo "$CLIP_TXT" | grep -q "RenkuOS QuickLook E2E"

# 4b. Live qlup switch to CSV table (same PID!)
hey "$SIG" qlup with path="$FIX/data.csv" >/dev/null 2>&1
sleep 1.5
kill -0 "$QL_PID"
T2="$(hey -o "$SIG" get Title of Window 0 2>/dev/null | tr -d '\r\n' || true)"
echo "Window title 2 (after qlup): $T2"
echo "$T2" | grep -q "data.csv"
e2e_screenshot quicklook_csv

# 4c. Live qltg switch to SVG (same PID!)
hey "$SIG" qltg with path="$FIX/sample.svg" >/dev/null 2>&1
sleep 1.5
kill -0 "$QL_PID"
T3="$(hey -o "$SIG" get Title of Window 0 2>/dev/null | tr -d '\r\n' || true)"
echo "Window title 3 (after qltg switch): $T3"
echo "$T3" | grep -q "sample.svg"
e2e_screenshot quicklook_svg

# 4d. Live qltg on SAME path toggles QuickLook closed cleanly!
hey "$SIG" qltg with path="$FIX/sample.svg" >/dev/null 2>&1
CLOSED=0
for _ in $(seq 1 20); do
  if ! kill -0 "$QL_PID" 2>/dev/null; then
    CLOSED=1
    break
  fi
  sleep 0.3
done
test "$CLOSED" -eq 1
wait "$QL_PID" || true
echo "Tracker IPC qlup/qltg live-switch, B_COPY, and toggle-close verified"

echo "=== [RenkuQuickLook E2E] PASS ==="
