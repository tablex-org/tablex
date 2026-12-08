#!/usr/bin/env bash
# Visual sweep that needs no desktop session (works while the Mac is locked): renders every UI scenario,
# the capture seeds and a few scripted interactions offscreen through GPUI's headless Metal renderer, then
# prints the path of the index.html contact sheet (summary.txt lists each job with its PNGs).
#
# Usage: scripts/ui-sweep.sh [OUTPUT_DIR]      (default: <repo>/target/ui-sweep)
#
# Environment (all optional):
#   TABLEX_SWEEP_FILTER    comma list of names, substring match (history,find-data,value-panel)
#   TABLEX_SWEEP_THEMES    dark,light (default)
#   TABLEX_SWEEP_FIXTURES  default fixture of each scenario; "all" adds populated, pending-edits, empty, ...
#   TABLEX_SWEEP_SIZES     1360x860 (default); e.g. 1360x860,1000x700,800x600
#   TABLEX_SWEEP_LOCALE    en (default), vi or zh: the language of the whole sweep
#   CARGO_JOBS             cargo -j value (default 4)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${1:-${ROOT}/target/ui-sweep}"
mkdir -p "${OUT}"
OUT="$(cd "${OUT}" && pwd)"

cd "${ROOT}"
# One cargo at a time on this machine.
while pgrep -x cargo >/dev/null; do sleep 20; done

status=0
TABLEX_CAPTURE_DIR="${OUT}" RUST_MIN_STACK=16777216 CARGO_INCREMENTAL=0 \
  cargo test -j "${CARGO_JOBS:-4}" -p tablex-gpui --features bench,ui-scenarios \
  capture_ui_sweep -- --ignored --nocapture --test-threads=1 2>&1 | sed -E 's/\{"event".*$//' | grep -v '^$' || status=$?

echo "index: ${OUT}/index.html"
echo "summary: ${OUT}/summary.txt"
exit "${status}"
