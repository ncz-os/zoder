#!/usr/bin/env bash
# Reproducible CPU-level (target-cpu) benchmark for zoder and zeroclaw.
#
# Answers: is shipping a higher x86-64 microarchitecture level worth it? It
# builds the same sources for x86-64-v2 / v3 / v4, records build time and
# binary size, then times the CPU-bound, LLM-free paths of both projects and
# reports median/stddev per workload with the % delta vs the v2 baseline.
#
#   bench/cpu-levels/run.sh [--runs N] [--workdir DIR] [--no-build] [--only LEVELS]
#
# Everything it produces lives under the workdir (a real disk path, never
# tmpfs — it checks with findmnt and refuses to run on one), and it deletes
# target/ trees at the end unless KEEP_TARGETS=1.
#
# Rules this script obeys:
#   * no network and no LLM calls — only `cargo build`/`cargo bench` and the
#     deterministic local harness under bench/cpu-levels/harness/;
#   * it never runs a binary the host CPU cannot execute (it reads the
#     supported levels from `ld.so --help` and skips the rest);
#   * it respects each repo's own rustflags: a level override is APPENDED to
#     whatever the repo (or the caller's RUSTFLAGS) already sets, so flags
#     such as zeroclaw's `-C link-arg=-static` are preserved;
#   * timing prefers hyperfine and falls back to a timed loop of >=10 runs.
set -euo pipefail

RUNS=10
WORKDIR=""
DO_BUILD=1
LEVELS_WANTED="v2 v3 v4"
ITER_MS_TARGET=4        # per-run wall time we aim for (hyperfine is happy at ~4ms)

while [ $# -gt 0 ]; do
  case "$1" in
    --runs) RUNS="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --no-build) DO_BUILD=0; shift ;;
    --only) LEVELS_WANTED="$2"; shift 2 ;;
    -h|--help) sed -n '2,25p' "$0"; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 64 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ZODER_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
WORKDIR="${WORKDIR:-$ZODER_ROOT/.bench-work}"
OUT_DIR="$SCRIPT_DIR/out"
LOG_DIR="$WORKDIR/logs"
mkdir -p "$OUT_DIR" "$LOG_DIR"

log() { printf '[cpu-levels] %s\n' "$*" >&2; }
die() { printf '[cpu-levels] error: %s\n' "$*" >&2; exit 1; }

# Remove the large per-level build dirs. Reached from the normal path, from
# `die`, and from a signal trap, so an aborted run does not leave tens of GB of
# target/ trees behind on a shared host. KEEP_TARGETS=1 opts out for debugging.
cleanup_targets() {
  [ "${KEEP_TARGETS:-0}" = 1 ] && return 0
  [ -n "${WORKDIR:-}" ] || return 0
  rm -rf "$WORKDIR"/zoder-* "$WORKDIR"/zeroclaw-* "$WORKDIR"/zc-t-* "$WORKDIR"/t-* \
         "$WORKDIR"/harness-* "$WORKDIR"/wd-* 2>/dev/null || true
  find "${ZODER_ROOT:-}" -maxdepth 2 -name target -type d -prune -exec rm -rf {} + 2>/dev/null || true
  find "${ZC_SRC:-}" -maxdepth 2 -name target -type d -prune -exec rm -rf {} + 2>/dev/null || true
}
trap 'cleanup_targets' EXIT
trap 'cleanup_targets; exit 130' INT
trap 'cleanup_targets; exit 143' TERM

# --- guard: never benchmark from a RAM-backed filesystem -------------------
fs_type_of() { findmnt -n -o FSTYPE --target "$1" 2>/dev/null || echo unknown; }
case "$(fs_type_of "$WORKDIR")" in
  tmpfs|ramfs) die "workdir $WORKDIR is on $(fs_type_of "$WORKDIR"); pick a real-disk path" ;;
esac

HOST="$(uname -n | cut -d. -f1)"
STAMP="${STAMP:-$(date +%Y%m%d)}"

# --- host ISA capability ---------------------------------------------------
mapfile -t SUPPORTED < <( { ld.so --help 2>/dev/null || /lib64/ld-linux-x86-64.so.2 --help 2>/dev/null; } \
  | sed -n 's/^[[:space:]]*x86-64-\(v[0-9]\).*[[:space:]](supported.*/\1/p' | sort -u)
if [ "${#SUPPORTED[@]}" -eq 0 ]; then
  # Older glibc prints "x86-64-v3 (supported, searched)" only in some
  # locales; fall back to /proc/cpuinfo feature checks.
  flags=$(grep -m1 '^flags' /proc/cpuinfo || true)
  SUPPORTED=()
  grep -qw 'sse4_2' <<<"$flags" && SUPPORTED+=(v2)
  grep -qw 'avx2'   <<<"$flags" && SUPPORTED+=(v3)
  grep -qw 'avx512f' <<<"$flags" && SUPPORTED+=(v4)
fi
[ "${#SUPPORTED[@]}" -gt 0 ] || die "cannot determine supported x86-64 levels"
mapfile -t LEVELS < <(printf '%s\n' "${SUPPORTED[@]}" | sort -u | tr '\n' ' ')
# Intersect with what the caller asked for, keeping the v2 -> v4 order.
LEVELS=()
for want in $LEVELS_WANTED; do
  for have in "${SUPPORTED[@]}"; do
    [ "$want" = "$have" ] && LEVELS+=("$want")
  done
done
[ "${#LEVELS[@]}" -gt 0 ] || die "none of [$LEVELS_WANTED] are supported here"
log "host=$HOST supported=${SUPPORTED[*]} benchmarking=${LEVELS[*]}"

# --- timing driver: hyperfine if present, else a timed loop ----------------
# Each timed block prints "<workload> <level> <median_ms> <stddev_ms>" on stdout.
TIMINGS="$OUT_DIR/timings.tsv"
: > "$TIMINGS"
have_hyperfine() { command -v hyperfine >/dev/null 2>&1; }
HAVE_HF=0; have_hyperfine && HAVE_HF=1

# time_cmd <workload> <level> <command...>
time_cmd() {
  local workload="$1" level="$2"; shift 2
  if [ "$HAVE_HF" = 1 ]; then
    local json="$OUT_DIR/hf-$(printf '%s' "$workload-$level" | tr '/ ' '__').json"
    hyperfine --warmup 2 --runs "$RUNS" --export-json "$json" --style none "$*" >/dev/null
    python3 - "$json" <<'PY'
import json, statistics, sys
d = json.load(open(sys.argv[1]))
times = [r["times"][0] * 1000.0 for r in d["results"]]
print(f"{statistics.median(times):.3f}\t{statistics.stdev(times) if len(times) > 1 else 0:.3f}")
PY
  else
    # Fallback path when hyperfine is absent. The command is rebuilt from the
    # original argv (not from one flattened "$*" word, which split multi-word
    # commands into extra argv entries the reader ignores). Each element is
    # passed through as its own argv entry and quoted for the child bash.
    bash -c "$*" >/dev/null 2>&1   # warmup
    # Every caller passes ONE command string, e.g.
    #   "$hb '$CORPUS' '$WORKDIR/wd-v2' --timed >/dev/null"
    # so the string must reach bash verbatim (it already carries shell quoting
    # and a redirect). Passing it as separate argv words, or re-quoting it,
    # would turn "… >/dev/null" into a single literal token and time nothing.
    python3 - "$RUNS" "$*" <<'PY'
import statistics, subprocess, sys
runs = int(sys.argv[1]); cmd = sys.argv[2]
times = []
for _ in range(runs):
    t = subprocess.run(["bash", "-c", "TIMEFORMAT=%R; time " + cmd],
                       stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, check=False)
    for line in reversed(t.stderr.decode().splitlines()):
        try:
            times.append(float(line.strip()) * 1000.0)
            break
        except ValueError:
            continue
print(f"{statistics.median(times):.3f}\t{statistics.stdev(times) if len(times) > 1 else 0:.3f}")
PY
  fi
}

record() { # record <workload> <level> <command...>
  local out ms sd
  out="$(time_cmd "$1" "$2" "${@:3}")"
  ms="$(cut -f1 <<<"$out")"
  sd="$(cut -f2 <<<"$out")"
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$ms" "$sd" >> "$TIMINGS"
  log "$1 @ $2: ${ms} ms (sd ${sd})"
}

# --- CPU-level build -------------------------------------------------------
# level_rustflags <level> <repo-dir>: the repo's own flags for this target
# (from `.cargo/config.toml`, when it pins x86_64-unknown-linux-gnu) plus the
# level override. Caller RUSTFLAGS, if any, are preserved in front.
level_rustflags() {
  local level="$1" repo="$2" base=""
  if [ -f "$repo/.cargo/config.toml" ]; then
    base="$(python3 - "$repo/.cargo/config.toml" <<'PY'
import sys
try:
    import tomllib
except ImportError:  # pragma: no cover - py<3.11
    sys.stderr.write("level_rustflags: tomllib unavailable (need Python >= 3.11)\n")
    sys.exit(2)
with open(sys.argv[1], "rb") as fh:
    cfg = tomllib.load(fh)
flags = cfg.get("target", {}).get("x86_64-unknown-linux-gnu", {}).get("rustflags", [])
words = [str(w) for w in flags]
# Drop an existing target-cpu/target-feature pin (the level override replaces
# it). A "-C <flag>" pair must be dropped as a unit, otherwise the "-C" is
# emitted alone and the build fails; a standalone "-C" followed by an
# unrelated flag is preserved as a pair.
out, i = [], 0
while i < len(words):
    w = words[i]
    if w in ("-C",) and i + 1 < len(words):
        nxt = words[i + 1]
        if nxt.startswith("target-cpu=") or nxt.startswith("target-feature="):
            i += 2  # drop the whole override pair
            continue
        out.extend((w, nxt))
        i += 2
        continue
    if w.startswith("-Ctarget-cpu=") or w.startswith("-Ctarget-feature="):
        i += 1
        continue
    out.append(w)
    i += 1
print(" ".join(out))
PY
)" || die "level_rustflags: could not read $repo/.cargo/config.toml"
  fi
  # Join non-empty pieces so an unset caller RUSTFLAGS does not leave a
  # leading space that later gets re-split as an empty argument.
  printf '%s' "${RUSTFLAGS:-} $base -C target-cpu=x86-64-$level" \
    | tr -s ' ' | sed -e 's/^ //' -e 's/ $//'
}

result_file="$OUT_DIR/builds.tsv"
: > "$result_file"

build_one() { # build_one <project> <repo> <level> <target-dir> <bin>...
  local project="$1" repo="$2" level="$3" tdir="$4"; shift 4
  local flags logf start end secs size
  flags="$(level_rustflags "$level" "$repo")"
  logf="$LOG_DIR/$project-$level-build.log"
  log "building $project @ x86-64-$level"
  start=$(date +%s%N)
  # Clean per-level target dir: a reused dir would link cached dependencies
  # built for another level and report the wrong binary size.
  rm -rf "$tdir"
  ( cd "$repo" && RUSTFLAGS="$flags" cargo build --release "$@" --target-dir "$tdir" ) >"$logf" 2>&1 \
    || { tail -20 "$logf" >&2; die "$project @ $level build failed (log: $logf)"; }
  end=$(date +%s%N)
  secs=$(python3 -c "print(f'{($end-$start)/1e9:.1f}')")
  # Size = bytes of the shipped executables in release/ (strip is on in both
  # repos' release profiles, so this is what an artifact would weigh).
  size=$(du -b "$tdir"/release/* 2>/dev/null | awk '$2 !~ /\/$/ {s+=$1} END{print s+0}')
  printf '%s\t%s-x86-64-%s\t%s\t%s\t%s\n' "$project" "$project" "$level" "$secs" "$size" "$logf" >> "$result_file"
  log "$project @ $level: ${secs}s build, ${size} B binaries"
}

# --- harness build (for the zoder workloads) --------------------------------
HARNESS_DIR="$ZODER_ROOT/bench/cpu-levels/harness/zeroscan"
build_harness() { # build_harness <level> -> prints binary path
  local level="$1" tdir="$WORKDIR/harness-$level" bin="$WORKDIR/harness-$level/release/zeroscan"
  if [ ! -x "$bin" ] || [ "$DO_BUILD" = 1 ]; then
    RUSTFLAGS="-C target-cpu=x86-64-$level" \
      cargo build --release --manifest-path "$HARNESS_DIR/Cargo.toml" --target-dir "$tdir" \
      >>"$LOG_DIR/harness-$level-build.log" 2>&1
  fi
  printf '%s' "$bin"
}

CORPUS="${CORPUS:-$ZODER_ROOT/.bench-inputs/zeroclaw}"   # the large local repo
if [ ! -d "$CORPUS" ]; then
  die "corpus repo not found at $CORPUS (clone zeroclaw there; see the job notes)"
fi

# --- measure ----------------------------------------------------------------
for level in "${LEVELS[@]}"; do
  zoder_bin="$WORKDIR/zoder-$level/release/zoder"
  if [ "$DO_BUILD" = 1 ]; then
    build_one zoder "$ZODER_ROOT" "$level" "$WORKDIR/zoder-$level" --bin zoder
  fi
  hb="$(build_harness "$level")"

  # Workload: repo scan + diff parse + context packing + transcript JSON +
  # hashing + grep, all deterministic and LLM-free.
  for w in scan diff pack json hash regex; do
    record "zoder:$w" "$level" "$hb '$CORPUS' '$WORKDIR/wd-$level' --timed >/dev/null"
  done
  # Workload: the real zoder binary's config load+validate (corpus JSON parse,
  # glob matching, no network) — 100 invocations per run.
  if [ -x "$zoder_bin" ]; then
    export ZODER_HOME="$WORKDIR/zhome"
    mkdir -p "$ZODER_HOME"
    record "zoder:config-validate" "$level" \
      "for i in \$(seq 1 100); do '$zoder_bin' config --validate >/dev/null 2>&1; done"
  fi
done

# zeroclaw: same three levels. Its *default* feature set (gateway + channels +
# acp + prometheus + schema-export) drives a single >10-minute fat-LTO rustc
# invocation that this operator host could not finish, so the timing-comparable
# target is the lean `agent-runtime` bin — the subset that is the actual agent.
# The full default build is attempted once (v2 only) for the build-time/size
# datapoint, with a hard timeout, and reported as "not completed" if it does
# not finish.
ZC_SRC="${ZC_SRC:-$WORKDIR/zc-src}"
if [ -d "$ZC_SRC" ]; then
  for level in "${LEVELS[@]}"; do
    if [ "$DO_BUILD" = 1 ]; then
      build_one zeroclaw-lean "$ZC_SRC" "$level" "$WORKDIR/zeroclaw-lean-$level" \
        --bin zeroclaw --no-default-features --features agent-runtime
    fi
    zc="$WORKDIR/zeroclaw-lean-$level/release/zeroclaw"
    [ -x "$zc" ] || { log "zeroclaw lean bin missing for $level; skipping"; continue; }
    export ZEROCLAW_HOME="$WORKDIR/zchome"
    mkdir -p "$ZEROCLAW_HOME"
    # Version + help = CPU-free startup path (arg parse + dispatch).
    record "zeroclaw:startup" "$level" \
      "for i in \$(seq 1 50); do '$zc' --version >/dev/null 2>&1; done"
    # Config load + provider/integration registry render (no network, no LLM).
    record "zeroclaw:providers-list" "$level" \
      "for i in \$(seq 1 10); do '$zc' providers list >/dev/null 2>&1; done"
    # Host diagnostics: walks the config, env, tool probes and workspace. The
    # one local command with enough CPU work to be more than process startup.
    record "zeroclaw:doctor" "$level" \
      "'$zc' doctor >/dev/null 2>&1 || true"
  done
  if [ "$DO_BUILD" = 1 ] && [ "${ZC_FULL_BUILD:-0}" = 1 ]; then
    log "attempting the full default-feature zeroclaw build (v2, 25 min cap)"
    start=$(date +%s%N)
    if ( cd "$ZC_SRC" && RUSTFLAGS="$(level_rustflags v2 "$ZC_SRC")" \
         timeout 1500 cargo build --release --bin zeroclaw -p zeroclaw -p zerocode \
         --target-dir "$WORKDIR/zeroclaw-full-v2" ) >"$LOG_DIR/zeroclaw-full-v2-build.log" 2>&1; then
      end=$(date +%s%N)
      secs=$(python3 -c "print(f'{($end-$start)/1e9:.1f}')")
      size=$(du -b "$WORKDIR/zeroclaw-full-v2/release"/* 2>/dev/null | awk '$2 !~ /\/$/ {s+=$1} END{print s+0}')
      printf 'zeroclaw-full\tzeroclaw-full-x86-64-v2\t%s\t%s\t%s\n' "$secs" "$size" "$LOG_DIR/zeroclaw-full-v2-build.log" >> "$result_file"
      log "zeroclaw full @ v2: ${secs}s, ${size} B"
    else
      log "zeroclaw full default build did not complete within 25 min; recorded as incomplete"
      printf 'zeroclaw-full\tzeroclaw-full-x86-64-v2\t0\t0\tnot-completed\n' >> "$result_file"
    fi
  fi
else
  log "no zeroclaw source at $ZC_SRC; skipping zeroclaw builds"
fi

# --- correctness oracle: every level must print identical digests ----------
DIGESTS="$OUT_DIR/digests.txt"
: > "$DIGESTS"
for level in "${LEVELS[@]}"; do
  hb="$WORKDIR/harness-$level/release/zeroscan"
  [ -x "$hb" ] || continue
  echo "== $level" >> "$DIGESTS"
  if ! "$hb" "$CORPUS" "$WORKDIR/wd-$level" --digest >> "$DIGESTS"; then
    die "digest run failed for $level ($hb) — refusing to report correctness from partial digests"
  fi
  cat "$WORKDIR/wd-$level/digests.txt" >> "$DIGESTS" 2>/dev/null \
    || die "harness produced no digests.txt for $level"
  # digests.txt always begins with "files=… diff_bytes=…". An empty or
  # header-less file means the harness produced nothing usable.
  grep -q '^files=' "$WORKDIR/wd-$level/digests.txt" \
    || die "digest file for $level lacks the expected header"
done
log "digests written to $DIGESTS"

# --- report -----------------------------------------------------------------
python3 "$SCRIPT_DIR/report.py" \
  --timings "$TIMINGS" --builds "$result_file" --digests "$DIGESTS" \
  --host "$HOST" --stamp "$STAMP" --levels "${LEVELS[*]}" --runs "$RUNS" \
  --out "$SCRIPT_DIR/$HOST-$STAMP.md" \
  --json "$OUT_DIR/results.json" \
  --cpu-model "$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | head -1)" \
  --timer "$([ "$HAVE_HF" = 1 ] && echo hyperfine || echo 'timed loop (hyperfine absent)')"

log "deleting target/ trees"
cleanup_targets
log "done -> $SCRIPT_DIR/$HOST-$STAMP.md"
