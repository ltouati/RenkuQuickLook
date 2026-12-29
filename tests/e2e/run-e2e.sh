#!/bin/bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Deep QEMU E2E test suite for RenkuQuickLook with per-case ✓/✗ reporting.

set -euo pipefail

FIX="/tmp/ql_e2e"
SIG="application/x-vnd.RenkuOS-QuickLook"
rm -rf "$FIX" && mkdir -p "$FIX/subdir"

case_setup_all_11_fixtures() {
  test -x /boot/system/apps/QuickLook
  test -x /boot/system/bin/renku-quicklook-register-mime
  /boot/system/bin/renku-quicklook-register-mime
  catattr META:PPATH /boot/home/config/settings/mime_db/application/x-vnd.renkuos-quicklook | grep -q "/boot/system/apps/QuickLook"
  /boot/system/apps/QuickLook --help

  cat > "$FIX/readme.md" <<'EOF'
# RenkuOS QuickLook E2E

- Instant Spacebar preview
- Native HVIF icon and document inspection
EOF
  cat > "$FIX/sample.rs" <<'EOF'
// SPDX-License-Identifier: MIT
pub fn answer() -> u32 { 42 }
EOF
  cat > "$FIX/data.csv" <<'EOF'
App,Language,Status
QuickLook,Rust,Ready
Capture,Rust,Ready
Notes,Rust,Ready
EOF
  cat > "$FIX/sample.svg" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128">
  <rect width="128" height="128" fill="#336698"/>
  <circle cx="64" cy="64" r="40" fill="#ffcb00"/>
</svg>
EOF
  screenshot -s "$FIX/sample.png" >/dev/null 2>&1 || true
  test -s "$FIX/sample.png"
  printf 'R0lGODlhBAAEAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQACgAAACwAAAAABAAEAAAICQABCBxIsCCAgAAh+QQBCgABACwAAAAABAAEAIEAAP8AAAAAAAAAAAAICQABCBxIsCCAgAA7' \
    | base64 -d > "$FIX/anim.gif"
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
  printf 'UklGRsgAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YaQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==' \
    | base64 -d > "$FIX/beep.wav"
  printf 'nested item\n' > "$FIX/subdir/item.txt"
  printf '\x00\x01\x02\x03BINARY_BLOB\x00\xff' > "$FIX/blob.bin"
  addattr -t string META:author "RenkuOS" "$FIX/blob.bin" || true
  mimeset -f "$FIX"/* >/dev/null 2>&1 || true
}

case_inspect_all_11_providers() {
  SYS_FONT="$(ls /boot/system/data/fonts/ttfonts/*.ttf 2>/dev/null | head -n 1 || true)"
  INSPECT_ARGS=(
    "$FIX/sample.png" "$FIX/anim.gif" "$FIX/sample.svg" "$FIX/data.csv"
    "$FIX/multi.pdf" "$FIX/sample.rs" "$FIX/readme.md" "$FIX/beep.wav"
    "$FIX/subdir" "$FIX/blob.bin"
  )
  [ -n "$SYS_FONT" ] && INSPECT_ARGS+=("$SYS_FONT")
  OUT="$(/boot/system/apps/QuickLook --inspect "${INSPECT_ARGS[@]}")"
  echo "$OUT"
  for kind in IMAGE ANIM SVG TABLE PDF TEXT MARKDOWN MEDIA FOLDER METADATA; do
    echo "$OUT" | grep -q "$kind"
  done
  [ -n "$SYS_FONT" ] && echo "$OUT" | grep -q "FONT"
}

case_headless_frames_multipage_and_media() {
  SYS_FONT="$(ls /boot/system/data/fonts/ttfonts/*.ttf 2>/dev/null | head -n 1 || true)"
  /boot/system/apps/QuickLook --headless-frames 2 --page 2 "$FIX/multi.pdf"
  /boot/system/apps/QuickLook --headless-frames 2 "$FIX/sample.svg"
  /boot/system/apps/QuickLook --headless-frames 2 "$FIX/data.csv"
  /boot/system/apps/QuickLook --headless-frames 2 "$FIX/beep.wav"
  [ -n "$SYS_FONT" ] && /boot/system/apps/QuickLook --headless-frames 2 "$SYS_FONT"
}

case_tracker_ipc_qlup_qltg_and_bcopy() {
  /boot/system/apps/QuickLook --locale fr "$FIX/readme.md" < /dev/null > /tmp/ql_ipc.log 2>&1 &
  QL_PID=$!
  e2e_wait_proc "apps/QuickLook" 15
  for _ in $(seq 1 15); do
    hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "readme.md" && break
    sleep 0.5
  done
  hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "readme.md"
  sleep 2
  e2e_screenshot quicklook_md_fr

  hey "$SIG" set Active of Window 0 to true >/dev/null 2>&1 || true
  for _ in $(seq 1 8); do
    clipboard -r >/dev/null 2>&1 || true
    hey "$SIG" let View 0 of Window 0 do COPY >/dev/null 2>&1 || true
    sleep 1
    clipboard -p 2>/dev/null | grep -q "RenkuOS QuickLook E2E" && break
  done
  echo "Clipboard after B_COPY: $(clipboard -p 2>/dev/null | head -n 1 || true)"
  clipboard -p 2>/dev/null | grep -q "RenkuOS QuickLook E2E"

  hey "$SIG" qlup with path="$FIX/data.csv" >/dev/null 2>&1
  for _ in $(seq 1 15); do
    hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "data.csv" && break
    sleep 0.5
  done
  kill -0 "$QL_PID"
  hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "data.csv"
  e2e_screenshot quicklook_csv

  hey "$SIG" qltg with path="$FIX/sample.svg" >/dev/null 2>&1
  for _ in $(seq 1 15); do
    hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "sample.svg" && break
    sleep 0.5
  done
  kill -0 "$QL_PID"
  hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "sample.svg"
  e2e_screenshot quicklook_svg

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
}

case_image_bcopy_and_qltg_toggle() {
  /boot/system/apps/QuickLook "$FIX/sample.png" < /dev/null > /tmp/ql_img_e2e.log 2>&1 &
  QL_PID=$!
  e2e_wait_proc "apps/QuickLook" 15
  for _ in $(seq 1 15); do
    hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "sample.png" && break
    sleep 0.5
  done
  hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "sample.png"
  sleep 1
  e2e_screenshot quicklook_png

  hey "$SIG" set Active of Window 0 to true >/dev/null 2>&1 || true
  CLIP_IMG_OK=0
  for _ in $(seq 1 8); do
    clipboard -r >/dev/null 2>&1 || true
    hey "$SIG" let View 0 of Window 0 do COPY >/dev/null 2>&1 || true
    sleep 1
    if clipboard -d 2>/dev/null | grep -q "be:bitmap"; then
      CLIP_IMG_OK=1
      break
    fi
  done
  echo "Clipboard debug after PNG B_COPY:"
  clipboard -d 2>/dev/null | head -n 12 || true
  test "$CLIP_IMG_OK" -eq 1

  hey "$SIG" qltg with path="$FIX/sample.png" >/dev/null 2>&1
  CLOSED=0
  for _ in $(seq 1 20); do
    if ! kill -0 "$QL_PID" 2>/dev/null; then
      CLOSED=1
      break
    fi
    sleep 0.3
  done
  test "$CLOSED" -eq 1
  wait "$QL_PID"
}

case_live_media_session_open_and_clean_shutdown() {
  # Build a clean 1-second 16kHz 16-bit mono PCM WAV so MediaSession opens a real
  # BMediaFile + BSoundPlayer and stays active until clean qltg shutdown.
  {
    printf 'RIFF\x24\x7d\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x7d\x00\x00'
    dd if=/dev/zero bs=32000 count=1 2>/dev/null
  } > "$FIX/tone.wav"
  mimeset -f "$FIX/tone.wav" >/dev/null 2>&1 || true

  /boot/system/apps/QuickLook "$FIX/tone.wav" < /dev/null > /tmp/ql_media_e2e.log 2>&1 &
  QL_PID=$!
  e2e_wait_proc "apps/QuickLook" 15
  for _ in $(seq 1 15); do
    hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "tone.wav" && break
    sleep 0.5
  done
  hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "tone.wav"
  sleep 1
  e2e_screenshot quicklook_wav

  # Optionally also exercise an MP4 video MediaSession if ffmpeg is installed in the image.
  CLOSE_TARGET="$FIX/tone.wav"
  if command -v ffmpeg >/dev/null 2>&1; then
    if ffmpeg -y -loglevel error -f lavfi -i color=c=blue:s=160x120:d=1 \
      -f lavfi -i anullsrc=r=16000:cl=mono -t 1 -c:v mpeg4 -pix_fmt yuv420p \
      "$FIX/clip.mp4" >/dev/null 2>&1 && test -s "$FIX/clip.mp4"; then
      mimeset -f "$FIX/clip.mp4" >/dev/null 2>&1 || true
      hey "$SIG" qlup with path="$FIX/clip.mp4" >/dev/null 2>&1
      for _ in $(seq 1 15); do
        hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "clip.mp4" && break
        sleep 0.5
      done
      kill -0 "$QL_PID"
      hey -o "$SIG" get Title of Window 0 2>/dev/null | grep -q "clip.mp4"
      sleep 1
      e2e_screenshot quicklook_mp4
      CLOSE_TARGET="$FIX/clip.mp4"
    fi
  fi

  # Verify clean MediaSession / BSoundPlayer shutdown without hanging.
  hey "$SIG" qltg with path="$CLOSE_TARGET" >/dev/null 2>&1
  CLOSED=0
  for _ in $(seq 1 30); do
    if ! kill -0 "$QL_PID" 2>/dev/null; then
      CLOSED=1
      break
    fi
    sleep 0.3
  done
  if [ "$CLOSED" -ne 1 ]; then
    kill -9 "$QL_PID" 2>/dev/null || true
    wait "$QL_PID" 2>/dev/null || true
    echo "ERROR: QuickLook hung during MediaSession shutdown" >&2
    return 1
  fi
  wait "$QL_PID"
}

e2e_run "CLI --help and 11-format fixture setup (incl. GIF, WAV, PDF, BFS attrs)" case_setup_all_11_fixtures
e2e_run "Full 11-provider --inspect matrix (IMAGE..METADATA+FONT)" case_inspect_all_11_providers
e2e_run "Headless GPUI render smoke (--page 2 PDF, SVG, CSV, WAV, TTF)" case_headless_frames_multipage_and_media
e2e_run "Live Tracker IPC (qlup/qltg live switch, B_COPY clipboard & qltg toggle-close)" case_tracker_ipc_qlup_qltg_and_bcopy
e2e_run "PNG B_COPY image clipboard (be:bitmap) & clean qltg toggle-close" case_image_bcopy_and_qltg_toggle
e2e_run "Live WAV/MP4 MediaSession open & clean shutdown without hang" case_live_media_session_open_and_clean_shutdown
