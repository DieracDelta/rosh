#!/usr/bin/env bash
# Every benchmark behind BENCHMARKS.md, on reserved cores, with what is
# needed to read the results in one folder.
#
#   bench/run.sh                      # everything, about 75 minutes
#   REPEAT=1 bench/run.sh             # one run of each workload, not three
#   SUITES="core mosh" bench/run.sh   # only these suites of compare.py
#   NO_RESERVE=1 bench/run.sh         # without bench-cores (to try it out)
#
# The folder (bench/charts.py reads it):
#   env.txt                  the commit, the machine, the versions
#   core.json ...            one file per suite of bench/compare.py, and its log
#   emubench.log             cargo run --release --example emubench
#   forwarding.log           the forwarding_throughput test
#   net_fuzz.log             3000 seeds of tests/net_fuzz.rs
#   predictbench-rosh.log    mosh's benchmark loop on rosh's client
#   predictbench-mosh.log    mosh's own (see MOSH_BENCH below)
#
# Each step runs under `bench-cores run`, which reserves CPUs for it while
# it runs and asks sudo to do so; building happens first, outside the
# reservation.
set -euo pipefail

REPO=$(cd "$(dirname "$0")/.." && pwd)
REPEAT=${REPEAT:-3}
SUITES=${SUITES:-"core mosh network streams"}
# mosh's benchmark program is not in the mosh package. Build it from mosh's
# source tree (rm -rf m4; autoreconf -fi; ./configure --enable-examples;
# make) in `nix develop nixpkgs#mosh`, and point this at
# src/examples/benchmark.
MOSH_BENCH=${MOSH_BENCH:-/tmp/mosh-build/src/examples/benchmark}

if [[ -z ${IN_NIX_SHELL:-} ]]; then
  cd "$REPO"
  if [[ -n $(git status --porcelain) ]]; then
    echo "error: $REPO has uncommitted changes: the results would not be a commit's" >&2
    git status --short >&2
    exit 1
  fi
  exec nix develop "$REPO" --command bash "$0" "$@"
fi

cd "$REPO"
# Over ssh, mosh-server binds only to the address in SSH_CONNECTION, not
# to 127.0.0.1 where compare.py's proxy sends.
unset SSH_CONNECTION SSH_CLIENT

COMMIT=$(git rev-parse --short HEAD)
OUT=${OUT:-/tmp/rosh-bench-$(date +%F)-$COMMIT}
mkdir -p "$OUT"
echo "==> results go to $OUT"

echo "==> building (outside the reservation)"
cargo build --release
cargo build --release --example emubench --example predictbench
cargo test --release --test client_pty --test net_fuzz --no-run
MOSH=$(nix build --no-link --print-out-paths --inputs-from . nixpkgs#mosh)/bin
PY=$(command -v python3)

if [[ -n ${NO_RESERVE:-} ]]; then
  reserve=()
  reserved="no (NO_RESERVE)"
else
  command -v bench-cores >/dev/null || {
    echo "error: bench-cores is not on PATH (NO_RESERVE=1 runs without it)" >&2
    exit 1
  }
  reserve=(bench-cores run --name rosh_bench)
  reserved="bench-cores run, for each step while it runs ($(bench-cores status 2>&1 | sed -n 's/.*default: \(.*\))/\1/p'))"
  # bench-cores asks sudo for each step: ask for the password once, now,
  # and keep sudo's login fresh, or a long step lets it expire and the
  # next one stops at a prompt that no log shows.
  sudo -v
  ( while sleep 50; do sudo -n -v 2>/dev/null || exit; done ) &
  KEEPALIVE=$!
  trap 'kill $KEEPALIVE 2>/dev/null' EXIT
fi

{
  echo "date:        $(date -Is)"
  echo "commit:      $(git rev-parse HEAD)"
  echo "subject:     $(git log -1 --format=%s)"
  echo "mosh:        $("$MOSH/mosh-server" --version 2>&1 | head -1)"
  echo "rustc:       $(rustc --version)"
  echo "python:      $("$PY" --version 2>&1)"
  echo "repeat:      $REPEAT"
  echo "suites:      $SUITES"
  echo "kernel:      $(uname -srm)"
  echo "cpu:         $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "nproc:       $(nproc)"
  echo "loadavg:     $(cat /proc/loadavg)"
  echo "reserved:    $reserved"
} | tee "$OUT/env.txt"

FAILED=()
run() { # run NAME COMMAND...: reserved, logged to $OUT/NAME.log, keep going on failure
  local name=$1; shift
  echo "==> $name"
  local rc=0
  "${reserve[@]}" "$@" 2>&1 | tee "$OUT/$name.log" || rc=$?
  if (( rc != 0 )); then
    echo "!! $name exited $rc" | tee -a "$OUT/$name.log"
    FAILED+=("$name")
  fi
}

for suite in $SUITES; do
  run "$suite" "$PY" -I bench/compare.py --mosh "$MOSH" --rosh target/release \
    --suite "$suite" ${WORKLOADS:+--workloads "$WORKLOADS"} --repeat "$REPEAT" --json "$OUT/$suite.json"
done
run emubench target/release/examples/emubench
run forwarding cargo test --release --test client_pty forwarding_throughput -- --ignored --nocapture
run net_fuzz env ROSH_FUZZ_SEEDS=3000 cargo test --release --test net_fuzz
run predictbench-rosh bash -c 'for i in 1 2 3; do target/release/examples/predictbench 100000; done'
if [[ -x $MOSH_BENCH ]]; then
  run predictbench-mosh bash -c "TIMEFORMAT='100000 keystrokes at 80x24: %R s'; for i in 1 2 3; do time '$MOSH_BENCH' 100000 >/dev/null; done"
else
  echo "(no mosh benchmark program at $MOSH_BENCH: skipped)" | tee "$OUT/predictbench-mosh.log"
fi

echo "loadavg after: $(cat /proc/loadavg)" >> "$OUT/env.txt"
rm -rf bench/__pycache__
echo
if (( ${#FAILED[@]} )); then
  echo "Done with failures: ${FAILED[*]} (see their .log files)"
else
  echo "Done."
fi
echo "Results: $OUT"
