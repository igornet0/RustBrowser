#!/usr/bin/env bash
# P1 GUI acceptance run. Must be started from Terminal.app / a real desktop
# login (not a launchd/agent context): the first multi-paint happens in Metal,
# and MTLCompilerService is unreachable from an agent session.
#
# Usage:
#   scripts/p1_gui_bench.sh
#   RUST_BROWSER_FRAME_MAX_PIXELS=3000000 scripts/p1_gui_bench.sh   # default cap
#   SKIP_STRESS=1 scripts/p1_gui_bench.sh
#
# Writes per-test logs plus cpu.log (ps pcpu/rss samples) under OUT.
set -euo pipefail
cd "$(dirname "$0")/.."

OUT=${OUT:-/tmp/rb-p1-gui-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$OUT"
export RUST_BROWSER_EXE="$PWD/target/release/rust-browser"
export RUST_LOG=${RUST_LOG:-info,browser_ipc=debug}

echo "writing to $OUT"
cargo build -p browser-app --release

sampler() {
  while :; do
    # Browser stand-in is the test binary; Content is rust-browser.
    ps -axo pid,pcpu,rss,comm 2>/dev/null \
      | grep -E 'rust-browser|p1_e2e_metrics|p1_shm_e2e|p0_stress' \
      | grep -v grep >>"$OUT/cpu.log" || true
    sleep 1
  done
}
sampler & SAMPLE_PID=$!
trap 'kill "$SAMPLE_PID" 2>/dev/null || true' EXIT

run() {
  local name=$1
  shift
  printf '== %s ==\n' "$name" | tee -a "$OUT/summary.txt"
  if "$@" >"$OUT/$name.log" 2>&1; then
    printf '%s: ok\n' "$name" | tee -a "$OUT/summary.txt"
  else
    printf '%s: FAILED (see %s/%s.log)\n' "$name" "$OUT" "$name" | tee -a "$OUT/summary.txt"
  fi
}

# Phase costs scale with frame size; this is the only run that works without a
# long GUI session and gives the readback/publish split at full 5K.
run first_frame env RUST_BROWSER_FRAME_MAX_PIXELS=14745600 \
  cargo test -p browser-ipc --release --test p1_first_frame_phases -- --ignored --nocapture

run shm_e2e \
  cargo test -p browser-ipc --release --test p1_shm_e2e -- --ignored --nocapture

# Acceptance: 720p/1080p/1440p/5120x2880, 3 tabs, scroll + resize. Prints FPS,
# consume/e2e latency and stale counts; RUST_LOG=debug adds the phase split.
run e2e_shm env RUST_BROWSER_FRAME_MAX_PIXELS=14745600 \
  cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture

# Same flow over the binary v8 fallback for a side-by-side comparison. Keep
# the default 3 MP budget: a raw 5K frame (~56 MiB) does not fit the 16 MiB
# socket message, so the binary path is compared at the capped sizes.
run e2e_binary env RUST_BROWSER_FRAME_SHM=0 \
  cargo test -p browser-ipc --release --test p1_e2e_metrics -- --ignored --nocapture

if [ "${SKIP_STRESS:-0}" != "1" ]; then
  run stress \
    cargo test -p browser-ipc --release --test p0_stress -- --ignored --nocapture
fi

printf '\nResults in %s\n' "$OUT"
grep -H "P1.3\|requested\|^[0-9][0-9]*x[0-9]" "$OUT"/*.log 2>/dev/null | tail -40 || true
