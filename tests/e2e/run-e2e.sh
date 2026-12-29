#!/bin/bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Live QEMU E2E suite for RenkuQuickLook:
#   1. Verifies QuickLook installation, --help, and --inspect metadata CLI.
#   2. Launches QuickLook overlay on Markdown and PNG fixtures under software
#      rendering and captures live screenshots.

set -euo pipefail

echo "=== [RenkuQuickLook E2E] Starting ==="
test -x /boot/system/apps/QuickLook
/boot/system/apps/QuickLook --help >/dev/null

FIX="/tmp/ql_e2e"
rm -rf "$FIX"
mkdir -p "$FIX"
cat > "$FIX/readme.md" <<'MD'
# RenkuOS QuickLook E2E

- Instant Spacebar preview
- Native HVIF icon and document inspection
MD
screenshot -s "$FIX/sample.png" >/dev/null 2>&1 || true
mimeset -f "$FIX/readme.md" "$FIX/sample.png" >/dev/null 2>&1 || true

# 1. Inspect metadata CLI
INSPECT_OUT="$(/boot/system/apps/QuickLook --inspect "$FIX/readme.md")"
echo "QuickLook --inspect:"
echo "${INSPECT_OUT}"
test -n "${INSPECT_OUT}"

# 2. Live overlay preview on Markdown file (French locale)
/boot/system/apps/QuickLook --locale fr "$FIX/readme.md" </dev/null >/tmp/ql_md.log 2>&1 &
sleep 3
e2e_wait_proc "/boot/system/apps/QuickLook" 10
e2e_screenshot quicklook_md
e2e_kill_app "/boot/system/apps/QuickLook"
sleep 1

# 3. Live overlay preview on PNG image
if [ -s "$FIX/sample.png" ]; then
  /boot/system/apps/QuickLook "$FIX/sample.png" </dev/null >/tmp/ql_png.log 2>&1 &
  sleep 3
  e2e_wait_proc "/boot/system/apps/QuickLook" 10
  e2e_screenshot quicklook_png
  e2e_kill_app "/boot/system/apps/QuickLook"
fi

rm -rf "$FIX"
echo "=== [RenkuQuickLook E2E] PASS ==="
