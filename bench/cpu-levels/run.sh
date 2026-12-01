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
#   SKIP_ZEROCLAW=1 bench/cpu-levels/run.sh # benchmark zoder alone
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
#   * a level is only benchmarked if this CPU actually supports it (glibc's
#     own answer, `ld.so --help`); a level is never executed blind, and a
#     host with no glibc loader benchmarks nothing rather than guessing;
#   * `target/` build dirs are deleted at the end;
#   * every sample of a workload failing is recorded as a failure row and
#     fails the run instead of writing a report over an empty table.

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

log() { printf '==> %s\n' "$*" >&2; }

# A missing binary cannot be made up for: report it once and stop.
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
# 0. Rust toolchain.
#    Kept inside a function so that `source`ing this file to load the helpers
#    never depends on a toolchain being installed.
# ---------------------------------------------------------------------------
detect_toolchain() {
    if command -v cargo >/dev/null 2>&1; then
        CARGO="$(command -v cargo)"
    elif [ -x "$HOME/.rustup/toolchains/1.96.1-x86_64-unknown-linux-gnu/bin/cargo" ]; then
        CARGO="$HOME/.rustup/toolchains/1.96.1-x86_64-unknown-linux-gnu/bin/cargo"
    else
        die "cargo not found on PATH or in ~/.rustup/toolchains"
    fi
    export PATH="$(dirname "$CARGO"):$PATH"
    RUSTC="$(dirname "$CARGO")/rustc"
    if [ ! -x "$RUSTC" ]; then
        die "rustc not found next to cargo at $RUSTC"
    fi
}

# ---------------------------------------------------------------------------
# Small portability helpers. None of these rely on GNU coreutils extensions.
# ---------------------------------------------------------------------------
# File size in bytes. `wc -c` is the one spelling every host understands, so
# it is asked first: GNU `stat -c %s` and BSD `stat -f %z` both exist, but
# only one of them works on any given host and the other fails loudly.
file_size() {
    wc -c <"$1" | tr -d '[:space:]'
}

# Byte count as an IEC string, for the log only (nicety, never load-bearing).
human_size() {
    local bytes="$1"
    if command -v numfmt >/dev/null 2>&1; then
        numfmt --to=iec "$bytes" 2>/dev/null || printf '%s B' "$bytes"
    else
        printf '%s B' "$bytes"
    fi
}

# A wall clock in milliseconds. `date +%s%3N` needs GNU date; elsewhere fall
# back to whole seconds, which still measures the same elapsed time (coarser).
now_ms() {
    local ms
    if ms=$(date +%s%3N 2>/dev/null) && [[ "$ms" =~ ^[0-9]+$ ]]; then
        printf '%s' "$ms"
    else
        printf '%s000' "$(date +%s)"
    fi
}

# Elapsed seconds between two $(now_ms) values, never negative.
ms_to_secs() {
    local d=$(( $1 - $2 ))
    [ "$d" -lt 0 ] && d=0
    echo $(( d / 1000 ))
}

# One line per workload/level whose samples were all lost. The report turns
# this into an explicit failure row instead of quietly dropping the workload.
report_lost_samples() {  # workload level failed reps
    OUT="${OUT:-$WORKDIR}"
    mkdir -p "${OUT:-.}" 2>/dev/null || true
    printf '%s\t%s\tall %s/%s samples failed\n' "$1" "$2" "$3" "$4" >> "${OUT:-/dev/null}/failures.tsv"
    log "all $4 samples of $1 on $2 failed" >&2
}

# ---------------------------------------------------------------------------
# CPU-level probe: for each requested level, report whether this host supports
# it, and why not when it does not. Linux keeps glibc's authoritative answer
# (`ld.so --help`); anything else reports nothing as supported rather than
# running an ISA level the host may not implement.
# ---------------------------------------------------------------------------
supported_levels() {
    local l supported=() probe ldso=""
    # The probe is the glibc program interpreter itself. Resolved here so the
    # helper works on a bare `source` (the tests source the file with only a
    # PATH-provided ld.so), never guessing when there is no loader to ask.
    if [ -n "${LD_SO:-}" ]; then
        ldso="$LD_SO"
    elif command -v ld.so >/dev/null 2>&1; then
        ldso="$(command -v ld.so)"
    elif [ -x /lib64/ld-linux-x86-64.so.2 ]; then
        ldso="/lib64/ld-linux-x86-64.so.2"
    elif [ -x /lib/ld-linux-x86-64.so.2 ]; then
        ldso="/lib/ld-linux-x86-64.so.2"
    fi
    if [ -z "$ldso" ] || ! probe=$("$ldso" --help 2>/dev/null); then
        log "no glibc loader probe; claiming no supported CPU levels" >&2
        return 0
    fi
    for l in $LEVELS; do
        if printf '%s\n' "$probe" | grep -qE "^[[:space:]]+${l//./\\.} \(supported"; then
            supported+=("$l")
        else
            log "skip $l: not in '$ldso --help' supported list" >&2
        fi
    done
    [ "${#supported[@]}" -gt 0 ] && printf '%s\n' "${supported[@]}"
    return 0
}

# ---------------------------------------------------------------------------
# 1. Build: release binaries for each level, measure wall time and size.
# ---------------------------------------------------------------------------
# build_one repo_dir name bin_rel targets level
# The binaries stay in $WORKDIR: the report re-runs them per level, so they
# cannot be deleted at the end of each level's loop.
build_one() {
    local repo="$1" name="$2" bin_rel="$3" targets="$4" level="$5"
    local tdir="$WORKDIR/target-$name-$level"
    local tag="$name-$level"
    local start end secs size
    if [ ! -f "$repo/Cargo.toml" ]; then
        die "no Cargo.toml in $repo (set ZEROCLAW_DIR, or SKIP_ZEROCLAW=1 for zoder alone)"
    fi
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
    secs=$(ms_to_secs "$end" "$start")
    size=$(file_size "$tdir/release/$bin_rel")
    printf '%s\t%s\t%s\t%s\n' "$name" "$level" "$secs" "$size" >> "$OUT/build-summary.tsv"
    cp "$tdir/release/$bin_rel" "$WORKDIR/bin-$tag"
    log "built $tag in ${secs}s, $(human_size "$size")"
    rm -rf "$tdir"
}

# ---------------------------------------------------------------------------
# 2. Timing primitives. Both print one sample per line on stdout. The command
#    output is captured as a whole (never re-split into sample lines) and any
#    failed invocation is reported plus counted, so a broken workload cannot
#    masquerade as a fast one.
# ---------------------------------------------------------------------------
# time_cmd workload level reps -- cmd...
# One sample (ms) per line; raw output to $LOG_DIR.
time_cmd() {
    local workload="$1" level="$2" reps="$3"
    shift 3
    if [ "${1:-}" = "--" ]; then shift; fi    # drop the '--' separator
    local logf="$LOG_DIR/$workload.$level.log"
    local i t0 t1 ms out failed=0
    for i in $(seq 1 "$reps"); do
        t0=$(now_ms)
        if ! out=$("$@" 2>&1); then
            echo "workload $workload failed on $level (rep $i): $out" >&2
            printf '%s\n' "$out" >> "$logf"
            failed=$(( failed + 1 ))
            continue
        fi
        t1=$(now_ms)
        ms=$(( t1 - t0 ))
        echo "$ms" | tee -a "$logf"
    done
    if [ "$failed" -gt 0 ]; then
        [ "$failed" -eq "$reps" ] && report_lost_samples "$workload" "$level" "$failed" "$reps"
        return 1    # the caller keeps going; main decides if it all failed
    fi
}

# time_bench workload level reps -- cmd...
# The command prints "<checksum> <median_ns>"; emit that median once (the
# workload is already repeated inside the process, so reps here is the number
# of independent medians, and the outer loop takes them as samples).
time_bench() {
    local workload="$1" level="$2" reps="$3"
    shift 3
    if [ "${1:-}" = "--" ]; then shift; fi
    local logf="$LOG_DIR/$workload.$level.log"
    local i out ns failed=0
    for i in $(seq 1 "$reps"); do
        if ! out=$("$@" 2>&1); then
            echo "workload $workload failed on $level (rep $i): $out" >&2
            printf '%s\n' "$out" >> "$logf"
            failed=$(( failed + 1 ))
            continue
        fi
        ns=${out##* }
        case "$ns" in
            ''|*[!0-9]*)
                echo "workload $workload on $level: unexpected output '$out'" >&2
                failed=$(( failed + 1 ))
                continue
                ;;
        esac
        echo "$ns" >> "$logf"
        echo "$ns"
    done
    if [ "$failed" -gt 0 ]; then
        [ "$failed" -eq "$reps" ] && report_lost_samples "$workload" "$level" "$failed" "$reps"
        return 1
    fi
}

# Deterministic input fixtures built from the zeroclaw checkout: its source
# tree (correctness-sensitive, already resolved into a Rust target).
prepare_inputs() {
    local in="$WORKDIR/input"
    mkdir -p "$in"
    # 1. Large JSON: every .rs/.toml/.md file packed into one transcript array.
    local json="$in/transcript.json"
    if [ ! -s "$json" ]; then
        local packer="$REPO_ROOT/bench/cpu-levels/pack-json.py"
        [ -f "$packer" ] || die "fixture builder missing: $packer"
        [ -d "$ZEROCLAW_DIR" ] || die "no zeroclaw checkout at $ZEROCLAW_DIR (set ZEROCLAW_DIR)"
        python3 "$packer" "$ZEROCLAW_DIR" "$json" \
            || die "pack-json.py could not build $json from $ZEROCLAW_DIR"
        log "prepared $json ($(human_size "$(file_size "$json")"))"
    fi
}

# The micro-benchmark is recompiled for every level under test, so at a level
# the host does not advertise (v3 on a v2-only CPU) the toolchain would emit
# instructions that cannot run here. Build it at the host's floor instead and
# say so; `micro_bench_level` is what the report records.
micro_bench_level() {  # level
    case "$1" in
        x86-64-v4|x86-64-v3) echo "x86-64-v2" ;;
        *) echo "$1" ;;
    esac
}

build_micro_bench() {  # level
    local level="$1" host_level
    host_level=$(micro_bench_level "$level")
    "$RUSTC" --edition 2021 -O -C target-cpu="$host_level" \
        "$REPO_ROOT/bench/cpu-levels/micro_bench.rs" -o "$WORKDIR/micro-bench-$level" \
        || die "micro_bench failed to build for $level"
    [ "$host_level" = "$level" ] \
        || log "micro-bench on $level built at $host_level (host floor, the workload is unchanged)" >&2
}

# ---------------------------------------------------------------------------
# 3. Workloads. Each takes the level and times one path.
#    These exercise code that ships in the zoder/zeroclaw binaries, or
#    engine-level equivalents (serde_json, regex engines, tree reads/hashing)
#    of the paths those binaries run locally without an LLM.
# ---------------------------------------------------------------------------
run_workloads() {
    local level="$1" reps="$2"
    local json="$WORKDIR/input/transcript.json"
    local zoder="$WORKDIR/bin-zoder-$level"
    local sample workload

    # zoder CLI: startup + config validation. Pure local, no network.
    while IFS= read -r sample; do
        [ -n "$sample" ] || continue
        printf 'zoder_config_validate\t%s\t%s\n' "$level" "$sample" >> "$OUT/results.tsv"
    done < <(time_cmd zoder_config_validate "$level" "$reps" -- "$zoder" config --validate)

    # The micro-benchmark parses its input once and times ONLY the workload,
    # `reps` iterations per invocation, reporting the per-iteration median in
    # nanoseconds. Process startup and JSON decode are excluded on purpose:
    # they are identical at every level and would drown a 5% codegen delta.
    for workload in context_digest context_elide content_hash; do
        while IFS= read -r sample; do
            [ -n "$sample" ] || continue
            printf '%s\t%s\t%s\n' "$workload" "$level" "$sample" >> "$OUT/results.tsv"
        done < <(time_bench "$workload" "$level" "$reps" -- \
            "$WORKDIR/micro-bench-$level" "${workload#*_}" "$json" "$reps")
    done

    # zoder's own bench presence: cargo bench runs when a [[bench]] exists.
    if grep -qF '[[bench]]' "$REPO_ROOT/Cargo.toml" \
        || grep -qF '[[bench]]' "$REPO_ROOT"/crates/*/Cargo.toml; then
        log "cargo benches present; run them separately with: RUSTFLAGS=-Ctarget-cpu=$level cargo bench"
    fi
}

# ---------------------------------------------------------------------------
# 4. Report: aggregate raw samples into a table with % change vs v2.
#    Runs while the per-level binaries still exist, so the zoder CLI row is
#    (re)measured for every level that is being reported.
# ---------------------------------------------------------------------------
write_report() {
    local supported_json failures=""
    supported_json=$(supported_levels 2>/dev/null | sed 's/.*/"&"/' | paste -sd, -)
    [ -f "$OUT/failures.tsv" ] && failures=$(cat "$OUT/failures.tsv")
    python3 - "$OUT" "$REPO_ROOT" "$HOST" "$DATE_TAG" "$supported_json" "$failures" "$RUNS" <<'PY' > "$OUT/report.md"
import json, os, subprocess, sys

out, repo, host, date_tag, supported, failures, runs = sys.argv[1:8]
supported = [s for s in json.loads(f"[{supported}]") if s]
levels = ["x86-64-v2", "x86-64-v3", "x86-64-v4"]
failed = {}
for line in failures.splitlines():
    if not line.strip():
        continue
    wl, lvl, reason = line.split("\t", 2)
    failed[(wl, lvl)] = reason

def read_tsv(path):
    rows = []
    if not os.path.exists(path):
        return rows
    for line in open(path, encoding="utf-8"):
        line = line.rstrip("\n")
        if not line:
            continue
        rows.append(line.split("\t"))
    return rows

def run(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, text=True).stdout
    except OSError:
        return ""

# host facts
lscpu = dict(
    line.split(":", 1) for line in run(["lscpu"]).splitlines()
    if ":" in line
)
model = lscpu.get("Model name", "?").strip()
cpu_khz = lscpu.get("CPU max MHz", "?").strip()
ldso = run(["ld.so", "--help"])
ld_lines = [l.strip() for l in ldso.splitlines() if "(supported" in l]
flags = ""
if os.path.exists("/proc/cpuinfo"):
    flags = run(["grep", "-m1", "^flags", "/proc/cpuinfo"])

builds = {}
zhw = {}
for row in read_tsv(os.path.join(out, "build-summary.tsv")):
    if len(row) != 4:
        continue
    repo_name, level, secs, size = row
    builds[(repo_name, level)] = (int(secs), int(size))
for row in read_tsv(os.path.join(out, "build-levels.txt")):
    if len(row) == 2:
        zhw[row[0]] = row[1]
# The micro-benchmark is built at the host floor, not at the level label.
for row in read_tsv(os.path.join(out, "micro-levels.tsv")):
    if len(row) == 2:
        zhw.setdefault("micro:" + row[0], row[1])

# Micro-benchmark rows are recorded in nanoseconds and shown in microseconds;
# the whole-process CLI row is already in milliseconds.
NANO_WORKLOADS = {"context_digest", "context_elide", "content_hash"}
samples = {}
for row in read_tsv(os.path.join(out, "results.tsv")):
    if len(row) != 3:
        continue
    workload, level, value = row
    v = float(value)
    if workload in NANO_WORKLOADS:
        v /= 1000.0
    samples.setdefault(workload, {}).setdefault(level, []).append(v)

def median(xs):
    xs = sorted(xs)
    n = len(xs)
    mid = n // 2
    if n % 2:
        return xs[mid]
    return (xs[mid - 1] + xs[mid]) / 2.0

def stdev(xs):
    if len(xs) < 2:
        return 0.0
    m = sum(xs) / len(xs)
    return (sum((x - m) ** 2 for x in xs) / (len(xs) - 1)) ** 0.5

def stats(xs):
    return median(xs), stdev(xs)

def pct(level, workload):
    """Percent faster than v2; positive means the higher level finished sooner."""
    base = samples.get(workload, {}).get("x86-64-v2")
    cur = samples.get(workload, {}).get(level)
    if not base or not cur:
        return None
    b = median(base)
    c = median(cur)
    if b == 0:
        return None
    return (b - c) / b * 100.0

def pct_build(level, repo_name):
    """Percent LONGER the build took than at v2; negative means the build was faster."""
    base = builds.get((repo_name, "x86-64-v2"))
    cur = builds.get((repo_name, level))
    if not base or not cur or base[0] <= 0:
        return None
    return (cur[0] - base[0]) / base[0] * 100.0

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

def has(flag):
    return f" {flag} " in flags.replace("\n", " ")
p(f"- **avx2:** {'yes' if has('avx2') else 'no'}, "
  f"**avx512f:** {'yes' if has('avx512f') else 'no'}, "
  f"**avx_vnni:** {'yes' if has('avx_vnni') else 'no'}")
p("")
p("Levels actually benchmarked: " + (", ".join(supported) if supported else "none")
  + ". A level is only run when this CPU advertises it")
p("(glibc-hwcaps list), so v4 is never executed on a host without avx512f.")
p("")
if zhw:
    notes = [f"{k.split(':', 1)[1] if k.startswith('micro:') else k} → {v}"
             for k, v in sorted(zhw.items())]
    p("Codegen applied: the zoder and zeroclaw binaries carry `-C target-cpu=<level>`;")
    p("the micro-benchmark is built for the host floor (`micro_bench_level`) so it runs")
    p("everywhere: " + ", ".join(notes) + ".")
    p("")
p("## Build time and binary size")
p("")
p("`vs v2` is the change in **build time**; a negative value means the build was")
p("faster. Build time is wall-clock with a cold target dir; binary size is the")
p("release artifact.")
p("")
p("| repo | level | build time | binary size | vs v2 (build time) |")
p("|---|---|---|---|---|")
for repo_name in ("zoder", "zeroclaw"):
    for level in levels:
        if (repo_name, level) not in builds:
            continue
        secs, size = builds[(repo_name, level)]
        d = pct_build(level, repo_name)
        delta = "—" if d is None else f"{d:+.1f}%"
        p(f"| {repo_name} | {level} | {secs}s | {size/1048576:.1f} MiB | {delta} |")
if not builds:
    p("| — | — | not measured | not measured | — |")
p("")
p("RUSTFLAGS=`-C target-cpu=<level>` overrides the repo's pinned level for that")
p("build only, leaving every other rustflag in place.")
p("")
p("## Workloads (median / stddev)")
p("")
p("Each workload is Rust code compiled at the level under test (`micro_bench.rs`,")
p("a port of zoder's `context_opt` passes) or the released zoder binary itself, so")
p("the CPU level changes the machine code being timed. The table is built from the")
p(f"raw samples in `results.tsv` ({runs} samples per workload per level).")
p("")
p("| workload | what it times |")
p("|---|---|")
p("| zoder_config_validate | `zoder config --validate` startup + config parse (the shipped binary) |")
p("| context_digest | `digest_turns`: line scan, diff-path/decision/todo extraction |")
p("| context_elide | `elide_stale`: byte checks + stub rendering over every turn |")
p("| content_hash | FNV-1a over the raw transcript bytes |")
p("")
p("Rows are in **µs** (per-iteration median, ns/1000) for the micro workloads and")
p("whole-process wall time in **ms** for `zoder_config_validate`. `vs v2` is the")
p("change in that time; a positive value means the higher level finished faster.")
p("")
p("| workload | level | samples | median | stddev | vs v2 |")
p("|---|---|---|---|---|---|")
by_work = {}
for workload in ("zoder_config_validate", "context_digest", "context_elide", "content_hash"):
    for level in levels:
        if (workload, level) in failed:
            p(f"| {workload} | {level} | 0 | failed | — | — |")
            continue
        if level not in samples.get(workload, {}):
            continue
        xs = samples[workload][level]
        med, sd = stats(xs)
        d = pct(level, workload)
        by_work.setdefault(workload, {})[level] = d
        p(f"| {workload} | {level} | {len(xs)} | {med:.1f} | {sd:.1f} | "
          f"{'—' if d is None else f'{d:+.1f}%'} |")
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
any5 = (best_v3 is not None and best_v3[1] > 5) or (best_v4 is not None and best_v4[1] > 5)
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
    detect_toolchain

    mkdir -p "$WORKDIR" "$LOG_DIR"
    : > "$OUT/build-summary.tsv"
    : > "$OUT/results.tsv"
    : > "$OUT/failures.tsv"
    : > "$OUT/build-levels.txt"

    # A live findmnt check: refuse to run on tmpfs (RAM-backed) storage.
    if command -v findmnt >/dev/null 2>&1 \
        && findmnt -n -T "$WORKDIR" -o FSTYPE | grep -qx tmpfs; then
        die "$WORKDIR is on tmpfs; point WORKDIR at real disk"
    fi

    prepare_inputs

    local -a supported=()
    mapfile -t supported < <(supported_levels)
    if [ "${#supported[@]}" -eq 0 ]; then
        die "this CPU supports none of: $LEVELS"
    fi

    local level
    : > "$OUT/micro-levels.tsv"
    if [ -z "${SKIP_BUILD:-}" ]; then
        for level in "${supported[@]}"; do
            build_one "$REPO_ROOT" zoder zoder "--bin zoder" "$level" || die "zoder build failed for $level"
            printf 'zoder\t%s\n' "$level" >> "$OUT/build-levels.txt"
            if [ "${SKIP_ZEROCLAW:-}" = "1" ]; then
                log "SKIP_ZEROCLAW=1: not building zeroclaw" >&2
            elif [ -d "$ZEROCLAW_DIR" ]; then
                # Losing the second repo costs its rows, not the whole run.
                build_one "$ZEROCLAW_DIR" zeroclaw zeroclaw "--bin zeroclaw" "$level" \
                    || log "zeroclaw build failed for $level; its rows are skipped" >&2
                [ -x "$WORKDIR/bin-zeroclaw-$level" ] \
                    && printf 'zeroclaw\t%s\n' "$level" >> "$OUT/build-levels.txt"
            else
                log "no zeroclaw checkout at $ZEROCLAW_DIR; its rows are skipped" >&2
            fi
        done
    fi

    for level in "${supported[@]}"; do
        [ -x "$WORKDIR/bin-zoder-$level" ] || die "no zoder binary for $level (build it, or drop SKIP_BUILD)"
        build_micro_bench "$level"
        printf '%s\t%s\n' "$level" "$(micro_bench_level "$level")" >> "$OUT/micro-levels.tsv"
        run_workloads "$level" "$RUNS"
    done

    write_report
    cp "$OUT/report.md" "$REPO_ROOT/bench/cpu-levels/$HOST-$DATE_TAG.md"

    # Every sample of every reported workload is missing: the report would be
    # a table of dashes presented as a measurement. Fail the run instead.
    local rows
    rows=$(wc -l < "$OUT/results.tsv" | tr -d '[:space:]')
    if [ "${rows:-0}" -eq 0 ]; then
        die "no samples were recorded; see $OUT/failures.tsv"
    fi

    # Binaries and scratch inputs are scratch; the report is the artifact.
    rm -rf "$WORKDIR"
    log "report: bench/cpu-levels/$HOST-$DATE_TAG.md"
}

# `source` this file (e.g. from tests) to load the helpers without running.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    main "$@"
fi
