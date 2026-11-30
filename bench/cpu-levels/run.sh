#!/usr/bin/env bash
# CPU-level build/benchmark harness (x86-64-v2 vs v3 vs v4).
#
# Answers one question: is pinning a higher `target-cpu` worth it? It builds the
# release binaries of two repos (zoder, zeroclaw) three times, once per ISA
# level, and times the CPU-bound, LLM-free code paths that ship in those
# binaries. No network, no model calls, no product code changes.
#
# Usage (from anywhere; the script locates its own repo):
#   bench/cpu-levels/run.sh                 # full run, writes the report
#   LEVELS="x86-64-v2 x86-64-v3" bench/cpu-levels/run.sh
#   RUNS=10 bench/cpu-levels/run.sh         # samples per workload per level
#   SKIP_BUILD=1 bench/cpu-levels/run.sh    # reuse a previous build/ tree
#   ZEROCLAW_DIR=/path/to/zeroclaw bench/cpu-levels/run.sh
#
# Outputs (all outside the repo tree, under $OUT):
#   logs/            raw per-run timing logs (one file per workload/level)
#   build-summary.tsv  build time + binary size per repo/level
#   results.tsv      raw samples per workload/level/run
#
# Rules enforced here, not by convention:
#   * every build, target dir and scratch file lives on non-tmpfs storage
#     (findmnt-checked) inside the job workspace;
#   * a level is only benchmarked if this CPU actually supports it
#     (ld.so --help "supported" lines); v4 is never executed without avx512f;
#   * `target/` build dirs are deleted at the end.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
HOST="$(hostname -s)"
DATE_TAG="${DATE_TAG:-20261130}"
LEVELS="${LEVELS:-x86-64-v2 x86-64-v3 x86-64-v4}"
RUNS="${RUNS:-10}"
ZEROCLAW_DIR="${ZEROCLAW_DIR:-$REPO_ROOT/zeroclaw}"

# Scratch space: inside the job workspace, never /tmp or any tmpfs.
WORKDIR="${WORKDIR:-$REPO_ROOT/.cpu-levels-work}"
OUT="${OUT:-$REPO_ROOT/.cpu-levels-out}"
LOG_DIR="$OUT/logs"

# Rust toolchain: plain rustup layout, but the shims are not always on PATH.
if command -v cargo >/dev/null 2>&1; then
    CARGO="$(command -v cargo)"
elif [ -x "$HOME/.rustup/toolchains/1.96.1-x86_64-unknown-linux-gnu/bin/cargo" ]; then
    CARGO="$HOME/.rustup/toolchains/1.96.1-x86_64-unknown-linux-gnu/bin/cargo"
else
    echo "error: cargo not found on PATH or in ~/.rustup/toolchains" >&2
    exit 1
fi
export PATH="$(dirname "$CARGO"):$PATH"
RUSTC="$(dirname "$CARGO")/rustc"

mkdir -p "$WORKDIR" "$LOG_DIR"

# A live findmnt check: refuse to run on tmpfs (RAM-backed) storage.
if findmnt -n -T "$WORKDIR" -o FSTYPE | grep -qx tmpfs; then
    echo "error: $WORKDIR is on tmpfs; point WORKDIR at real disk" >&2
    exit 1
fi

log() { printf '==> %s\n' "$*" >&2; }
now_ms() { date +%s%N | cut -b1-13; }   # epoch milliseconds

# Report, for each requested level, whether this host supports it, and why.
supported_levels() {
    local l
    local supported=()
    for l in $LEVELS; do
        if ld.so --help 2>/dev/null | grep -qE "^[[:space:]]+$l \(supported"; then
            supported+=("$l")
        else
            log "skip $l: not in 'ld.so --help' supported list" >&2
        fi
    done
    [ "${#supported[@]}" -gt 0 ] && printf '%s\n' "${supported[@]}"
    return 0
}

# ---------------------------------------------------------------------------
# 1. Build: release binaries for each level, measure wall time and size.
# ---------------------------------------------------------------------------
# build_one repo_dir name bin_rel targets level
build_one() {
    local repo="$1" name="$2" bin_rel="$3" targets="$4" level="$5"
    local tdir="$WORKDIR/target-$name-$level"
    local tag="$name-$level"
    local start end secs size
    {
        echo "# repo:   $repo"
        echo "# level:  $level"
        echo "# flags:  -C target-cpu=$level"
        echo "# targets: ${targets:-<none>}"
    } > "$OUT/build-$tag.txt"
    start=$(now_ms)
    # RUSTFLAGS replaces any RUSTFLAGS the caller exported; -C target-cpu on
    # the command line wins over the repo's .cargo/config.toml target-cpu pin,
    # while every other flag in that config still applies. RUSTC_WORKSPACE_WRAPPER
    # is dropped because a cached (sccache) build would fake the build time.
    (
        cd "$repo"
        env -u RUSTC_WORKSPACE_WRAPPER \
            CARGO_TARGET_DIR="$tdir" \
            RUSTFLAGS="-C target-cpu=$level" \
            "$CARGO" build --release --locked --quiet $targets
    ) >> "$OUT/build-$tag.txt" 2>&1 || { echo "BUILD FAILED $tag" >&2; tail -20 "$OUT/build-$tag.txt" >&2; return 1; }
    end=$(now_ms)
    secs=$(( (end - start) / 1000 ))
    size=$(stat -c %s "$tdir/release/$bin_rel")
    printf '%s\t%s\t%s\t%s\n' "$name" "$level" "$secs" "$size" >> "$OUT/build-summary.tsv"
    cp "$tdir/release/$bin_rel" "$WORKDIR/bin-$tag"
    log "built $tag in ${secs}s, $(numfmt --to=iec "$size")"
    rm -rf "$tdir"
}

# ---------------------------------------------------------------------------
# 2. Timing primitive: hyperfine when present, otherwise an NN-run loop that
#    records every sample so the report can compute median and stddev.
# ---------------------------------------------------------------------------
# time_cmd workload level reps -- cmd...
# Prints one sample (ms) per line on stdout; raw output to $LOG_DIR.
time_cmd() {
    local workload="$1" level="$2" reps="$3"; shift 3; shift    # drop the '--' separator
    local logf="$LOG_DIR/$workload.$level.log"
    if command -v hyperfine >/dev/null 2>&1; then
        hyperfine --warmup 2 --runs "$reps" --export-json "$OUT/hyperfine-$workload.$level.json" \
            --output null "$*" >"$logf" 2>&1
        python3 - "$OUT/hyperfine-$workload.$level.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))["results"][0]
print("\n".join(f"{t*1000:.3f}" for t in d["times"]))
PY
    else
        local i t0 t1 ms out
        for i in $(seq 1 "$reps"); do
            t0=$(now_ms)
            if ! out=$("$@" 2>&1); then
                echo "workload $workload failed on $level: $out" >&2
                return 0    # a broken workload must not kill the other levels
            fi
            t1=$(now_ms)
            ms=$(( t1 - t0 ))
            echo "$ms" | tee -a "$logf"
        done
    fi
}

# time_bench workload level reps -- cmd...
# The command prints "<checksum> <median_ns>"; emit that median once (the
# workload is already repeated inside the process, so reps here is the number
# of independent medians, and the outer loop takes them as samples).
time_bench() {
    local workload="$1" level="$2" reps="$3"; shift 3; shift
    local logf="$LOG_DIR/$workload.$level.log"
    local i out ns
    for i in $(seq 1 "$reps"); do
        if ! out=$("$@" 2>&1); then
            echo "workload $workload failed on $level: $out" >&2
            return 0
        fi
        ns=${out##* }
        echo "$ns" >> "$logf"
        echo "$ns"
    done
}

# Deterministic input fixtures built from the zeroclaw checkout: its source
# tree (correctness-sensitive, already resolved into a Rust target).
prepare_inputs() {
    local in="$WORKDIR/input"
    mkdir -p "$in"
    # 1. Large JSON: every .rs file packed into one transcript-shaped array.
    local json="$in/transcript.json"
    if [ ! -s "$json" ]; then
        python3 "$REPO_ROOT/bench/cpu-levels/pack-json.py" "$ZEROCLAW_DIR" "$json"
        log "prepared $json ($(numfmt --to=iec "$(stat -c %s "$json")"))"
    fi
}

# ---------------------------------------------------------------------------
# 3. Workloads. Each takes the zoder bin dir / level and times one path.
#    These exercise code that ships in the zoder/zeroclaw binaries, or
#    engine-level equivalents (serde_json, regex engines, tree reads/hashing)
#    of the paths those binaries run locally without an LLM.
# ---------------------------------------------------------------------------
run_workloads() {
    local zbindir="$1" level="$2" reps="$3"
    local in="$WORKDIR/input"
    local json="$in/transcript.json"
    local zoder="$zbindir/bin-zoder-$level"
    local sample
    record() {  # record workload level sample-ms
        printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$OUT/results.tsv"
    }

    # zoder CLI: startup + config validation. Pure local, no network.
    while read -r sample; do record zoder_config_validate "$level" "$sample"; done < <(
        time_cmd zoder_config_validate "$level" "$reps" -- "$zoder" config --validate
    )

    # The micro-benchmark parses its input once and times ONLY the workload,
    # `reps` iterations per invocation, reporting the per-iteration median in
    # nanoseconds. Process startup and JSON decode are excluded on purpose:
    # they are identical at every level and would drown a 5% codegen delta.
    for work in digest elide hash; do
        local wl="context_$work"
        [ "$work" = "hash" ] && wl="content_hash"
        while read -r sample; do record "$wl" "$level" "$sample"; done < <(
            time_bench "$wl" "$level" "$reps" -- "$WORKDIR/micro-bench-$level" "$work" "$json" "$reps"
        )
    done

    # zoder's own bench presence: cargo bench runs when a [[bench]] exists.
    if grep -q '^\[\[bench\]\]' "$REPO_ROOT/Cargo.toml" "$REPO_ROOT"/crates/*/Cargo.toml 2>/dev/null; then
        log "cargo benches present; run them separately with: RUSTFLAGS=-Ctarget-cpu=$level cargo bench"
    fi
}

# ---------------------------------------------------------------------------
# 4. Report: aggregate raw samples into a table with % change vs v2.
# ---------------------------------------------------------------------------
write_report() {
    local supported_json
    supported_json=$(supported_levels | sed 's/.*/"&"/' | paste -sd, -)
    python3 - "$OUT" "$REPO_ROOT" "$HOST" "$DATE_TAG" "$supported_json" <<'PY' > "$OUT/report.md"
import json, os, statistics, subprocess, sys

out, repo, host, date_tag, supported = sys.argv[1:6]
supported = [s for s in json.loads(f"[{supported}]") if s]
levels = ["x86-64-v2", "x86-64-v3", "x86-64-v4"]

def read_tsv(path):
    rows = []
    if not os.path.exists(path):
        return rows
    for line in open(path):
        line = line.rstrip("\n")
        if not line:
            continue
        rows.append(line.split("\t"))
    return rows

# host facts
lscpu = dict(
    line.split(":", 1) for line in subprocess.run(["lscpu"], capture_output=True, text=True).stdout.splitlines()
    if ":" in line
)
model = lscpu.get("Model name", "?").strip()
cpu_khz = lscpu.get("CPU max MHz", "?").strip()
ldso = subprocess.run(["ld.so", "--help"], capture_output=True, text=True).stdout
ld_lines = [l.strip() for l in ldso.splitlines() if "(supported" in l]
flags = subprocess.run(["grep", "-m1", "^flags", "/proc/cpuinfo"], capture_output=True, text=True).stdout

builds = {}
for repo_name, level, secs, size in read_tsv(os.path.join(out, "build-summary.tsv")):
    builds[(repo_name, level)] = (int(secs), int(size))

# Micro-benchmark rows are recorded in nanoseconds and shown in microseconds;
# the whole-process CLI row is already in milliseconds.
NANO_WORKLOADS = {"context_digest", "context_elide", "content_hash"}
samples = {}
for workload, level, value in read_tsv(os.path.join(out, "results.tsv")):
    v = float(value)
    if workload in NANO_WORKLOADS:
        v /= 1000.0
    samples.setdefault(workload, {}).setdefault(level, []).append(v)

def stats(xs):
    return statistics.median(xs), (statistics.stdev(xs) if len(xs) > 1 else 0.0)

def pct(level, workload):
    base = samples.get(workload, {}).get("x86-64-v2")
    cur = samples.get(workload, {}).get(level)
    if not base or not cur:
        return None
    b, _ = stats(base)
    c, _ = stats(cur)
    return (b - c) / b * 100.0   # positive = faster than v2

p = print
p(f"# CPU-level builds: is x86-64-v3 / v4 worth it? — {host} — {date_tag}")
p("")
p("Measurement only: no product code changed. The question was whether pinning a")
p("higher `target-cpu` (zoder ships `x86-64-v2`; zeroclaw takes the toolchain")
p("default, i.e. `x86-64` v1) buys enough speed to offset distributing v3/v4")
p("artifacts and excluding older hosts.")
p("")
p("## Host CPU")
p("")
p(f"- **Model:** {model} (max {cpu_khz} MHz)")
p(f"- **glibc supported levels** (`ld.so --help`): {', '.join(ld_lines) or 'none'}")

def has(flag): return f" {flag} " in flags.replace("\n", " ")
p(f"- **avx2:** {'yes' if has('avx2') else 'no'}, "
  f"**avx512f:** {'yes' if has('avx512f') else 'no'}, "
  f"**avx_vnni:** {'yes' if has('avx_vnni') else 'no'}")
p("")
p("Levels actually benchmarked: " + (", ".join(supported) if supported else "none")
  + ". A level is only run when this CPU advertises it; v4 is never executed")
p("without avx512f.")
p("")
p("## Build time and binary size")
p("")
p("| repo | level | build time | binary size | vs v2 (time) |")
p("|---|---|---|---|---|")
for repo_name in ("zoder", "zeroclaw"):
    base = builds.get((repo_name, "x86-64-v2"))
    for level in levels:
        if (repo_name, level) not in builds:
            continue
        secs, size = builds[(repo_name, level)]
        delta = (
            f"{(secs - base[0]) / base[0] * 100:+.1f}%"
            if base and base[0] > 0 else "—"
        )
        p(f"| {repo_name} | {level} | {secs}s | {size/1048576:.1f} MiB | {delta} |")
p("")
p("Build time is wall-clock with a cold target dir; binary size is the stripped")
p("release artifact. RUSTFLAGS=`-C target-cpu=<level>` overrides the repo's")
p("pinned level for that build only, leaving every other rustflag in place.")
p("")
p("## Workloads (median / stddev, ms)")
p("")
p("Each workload is Rust code compiled at the level under test (`micro_bench.rs`,")
p("an exact port of zoder's `context_opt` passes) or the released zoder binary")
p("itself, so the CPU level changes the machine code being timed. Pipes through")
p("python/grep are deliberately absent: those processes are the same binary at")
p("every level, so timing them would only measure noise.")
p("")
p("| workload | what it times |")
p("|---|---|")
p("| zoder_config_validate | `zoder config --validate` startup + config parse (the shipped binary) |")
p("| context_digest | `digest_turns`: line scan, diff-path/decision/todo extraction |")
p("| context_elide | `elide_stale`: byte checks + stub rendering over every turn |")
p("| content_hash | FNV-1a over the raw transcript bytes |")
p("")
p("Micro-benchmark rows are in **µs** (per-iteration median, ns/1000); the")
p("`zoder_config_validate` row is whole-process wall time in **ms**.")
p("|---|---|---|---|---|---|")
by_work = {}
for workload in samples:
    for level in levels:
        if level not in samples[workload]:
            continue
        xs = samples[workload][level]
        med, sd = stats(xs)
        d = pct(level, workload)
        by_work.setdefault(workload, {})[level] = d
        p(f"| {workload} | {level} | {len(xs)} | {med:.1f} | {sd:.1f} | "
          f"{'—' if d is None else f'{d:+.1f}%'} |")
p("")
p("Positive `vs v2` means the higher level finished faster.")
p("")

p("## Conclusion")
p("")
p("Does any workload clear the 5% bar?")
p("")
best_v3 = best_v4 = None
for workload, rows in by_work.items():
    d3, d4 = rows.get("x86-64-v3"), rows.get("x86-64-v4")
    if d3 is not None and (best_v3 is None or d3 > best_v3[1]):
        best_v3 = (workload, d3)
    if d4 is not None and (best_v4 is None or d4 > best_v4[1]):
        best_v4 = (workload, d4)
    p(f"- **{workload}**: v3 {('—' if d3 is None else f'{d3:+.1f}%')}, "
      f"v4 {('—' if d4 is None else f'{d4:+.1f}%')}")
p("")
if best_v3:
    p(f"Best v3 gain: {best_v3[1]:+.1f}% on `{best_v3[0]}`"
      + (" — **clears 5%**." if best_v3[1] > 5 else " — below the 5% bar."))
if best_v4:
    p(f"Best v4 gain: {best_v4[1]:+.1f}% on `{best_v4[0]}`"
      + (" — **clears 5%**." if best_v4[1] > 5 else " — below the 5% bar."))

# Recommendation, derived from the numbers rather than hard-coded.
clears = lambda rows: any((r or -999) > 5 for r in rows.values())
any5 = (best_v3 and best_v3[1] > 5) or (best_v4 and best_v4[1] > 5)
p("")
if any5:
    p("A >5% win exists, so a higher baseline is worth considering for the desktop")
    p("shipping path — but only where the fleet's CPU floor allows it. v2 stays the")
    p("compatibility floor; treat v3/v4 as opt-in artifacts, not the default.")
else:
    p("No CPU-bound, LLM-free path gained 5% anywhere, so moving the baseline above")
    p("x86-64-v2 would not pay for the narrower hardware compatibility. Keep the")
    p("existing v2 pin.")
p("")

# reproducibility footer
p("## Reproduce")
p("")
p("```sh")
p("# from the repo root, on the host above:")
p("bench/cpu-levels/run.sh")
p("```")
p("")
p(f"Raw per-run logs and samples: `{os.path.relpath(out, repo)}/` "
  "(gitignored; regenerate with the script).")
PY
}

# ---------------------------------------------------------------------------
main() {
: > "$OUT/build-summary.tsv"
: > "$OUT/results.tsv"

mapfile -t SUPPORTED < <(supported_levels)
if [ "${#SUPPORTED[@]}" -eq 0 ]; then
    echo "error: this CPU supports none of: $LEVELS" >&2
    exit 1
fi

prepare_inputs

if [ -z "${SKIP_BUILD:-}" ]; then
    for level in "${SUPPORTED[@]}"; do
        build_one "$REPO_ROOT" zoder zoder "--bin zoder" "$level"
        build_one "$ZEROCLAW_DIR" zeroclaw zeroclaw "--bin zeroclaw" "$level"
    done
fi

for level in "${SUPPORTED[@]}"; do
    [ -x "$WORKDIR/bin-zoder-$level" ] || { log "no zoder binary for $level"; exit 1; }
    # Micro-benchmark compiled at this level (stdlib only, same codegen).
    "$RUSTC" --edition 2021 -O -C target-cpu="$level" \
        "$REPO_ROOT/bench/cpu-levels/micro_bench.rs" -o "$WORKDIR/micro-bench-$level" \
        || { log "micro_bench failed to build for $level"; exit 1; }
    run_workloads "$WORKDIR" "$level" "$RUNS"
    rm -f "$WORKDIR/bin-zoder-$level" "$WORKDIR/bin-zeroclaw-$level"
done

write_report
cp "$OUT/report.md" "$REPO_ROOT/bench/cpu-levels/$HOST-$DATE_TAG.md"

# Target dirs are deleted per build; drop the scratch inputs too.
rm -rf "$WORKDIR"
log "report: bench/cpu-levels/$HOST-$DATE_TAG.md"
}

# `source` this file (e.g. from tests) to load the helpers without running.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    main "$@"
fi
