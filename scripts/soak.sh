#!/usr/bin/env bash
# Memory soak of the real app: builds tablex-gpui with the `soak` feature and the SQLite and DuckDB drivers, runs the app
# (its real window and renderer) on a scripted loop of user actions for N minutes over generated fixture databases, and prints
# where the CSV of the samples and the summary (slopes per hour, registries, PASS/FAIL) are.
#
#   scripts/soak.sh [minutes]            default 30
#   SOAK_PROFILE=dist scripts/soak.sh    the profile to build (default release)
#   SOAK_OUT=/path scripts/soak.sh       where the CSV and the summary go (default target/soak/<timestamp>)
#   SOAK_BUILD_ONLY=1 scripts/soak.sh    build and stop
#   SOAK_SKIP_BUILD=1 scripts/soak.sh    run what is already built
#   SOAK_DISPLAY=host scripts/soak.sh    Linux only: use the session's own display instead of a private one
#   TABLEX_SOAK_STEPS=tables,sql,...     run only some steps of the loop (tables open scroll panel sql palette find schema data reopen reconnect)
#   TABLEX_SOAK_HEAP_DUMPS=10,40         jemalloc heap profiles after those iterations (LD_PRELOAD=libjemalloc.so.2 MALLOC_CONF=prof:true,prof_active:true)
#   MALLOC_ARENA_MAX=2 scripts/soak.sh   glibc arenas capped (the default allocator's growth in a soak is arena fragmentation, see the summary)
#
# On Linux the app runs in a private headless compositor (`mutter --headless --virtual-monitor 1920x1080`, Wayland socket
# `wayland-soak-<pid>`), started here and stopped when the run ends, so no window ever opens on the desktop. It renders on the
# machine's GPU through Vulkan (the same path as a desktop session); needs `mutter` and `dbus-run-session`.
#
# The run uses a scratch TABLEX_DATA_DIR and keeps every secret in memory: the user's data directory and the OS credential
# store are never opened. The exit status is 0 for PASS, 1 for FAIL.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
minutes="${1:-30}"
profile="${SOAK_PROFILE:-release}"
out="${SOAK_OUT:-$root/target/soak/$(date +%Y%m%d-%H%M%S)}"
case "$out" in /*) ;; *) out="$PWD/$out" ;; esac
cd "$root"

if [ -z "${SOAK_SKIP_BUILD:-}" ]; then
  if [ "$profile" = release ]; then profile_args=(--release); else profile_args=(--profile "$profile"); fi
  cargo build "${profile_args[@]}" -p tablex-gpui --features soak
  # The drivers: the same place and flags as the tests that load them (a stripped library can be refused by the loader).
  CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --manifest-path "$root/rust-engine/Cargo.toml" \
    -p dbengine-sqlite -p dbengine-duckdb --target-dir "$root/target/test-drivers"
fi
drivers="$root/target/test-drivers"
[ -z "${SOAK_BUILD_ONLY:-}" ] || exit 0

scratch="$(mktemp -d "${TMPDIR:-/tmp}/tablex-soak-XXXXXX")"
compositor=
socket=
cleanup() {
  [ -z "$compositor" ] || { pkill -f "wayland-display $socket" 2>/dev/null; kill "$compositor" 2>/dev/null; } || true
  rm -rf "$scratch"
}
trap cleanup EXIT
if [ "$(uname)" = Linux ] && [ "${SOAK_DISPLAY:-private}" != host ]; then
  command -v mutter >/dev/null && command -v dbus-run-session >/dev/null || { echo "soak: mutter and dbus-run-session are needed (or SOAK_DISPLAY=host)" >&2; exit 2; }
  export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
  socket="wayland-soak-$$"
  dbus-run-session -- mutter --headless --virtual-monitor 1920x1080 --wayland-display "$socket" --no-x11 >"$scratch/compositor.log" 2>&1 &
  compositor=$!
  for _ in $(seq 1 50); do [ -S "$XDG_RUNTIME_DIR/$socket" ] && break; sleep 0.2; done
  [ -S "$XDG_RUNTIME_DIR/$socket" ] || { echo "soak: the private compositor did not start:" >&2; cat "$scratch/compositor.log" >&2; exit 2; }
  export WAYLAND_DISPLAY="$socket"
  unset DISPLAY
  echo "soak: private compositor $socket (pid $compositor)"
fi
mkdir -p "$out"
echo "soak: $minutes min, data dir $scratch/data, output $out"
status=0
TABLEX_DATA_DIR="$scratch/data" \
TABLEX_DRIVER_DATA_DIR= \
TABLEX_SOAK="$minutes" \
TABLEX_SOAK_OUT="$out" \
TABLEX_SOAK_DRIVERS="$drivers/release" \
  "$root/target/$([ "$profile" = release ] && echo release || echo "$profile")/tablex-gpui" 2>&1 | tee "$out/run.log" || status=$?
echo "soak summary: $out/summary.txt"
echo "soak csv:     $out/soak.csv"
exit "$status"
