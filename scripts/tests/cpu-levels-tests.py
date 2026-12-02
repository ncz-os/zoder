#!/usr/bin/env python3
"""Regression tests for bench/cpu-levels/run.sh, the CPU-level harness.

The measurement this harness performs is only worth anything if it never
runs a binary this host cannot execute and never leaves gigabytes of build
output inside the repo. Both are properties of the script text plus a
sourced run of its pure helper, so they are checked offline here.

What broke without these tests:
  * `supported_levels` reported nothing, because a second `local supported`
    declaration wiped the array and `$LEVELS` was never word-split. The
    harness then "measured" v2/v3 with no support filter at all.
  * The top-level call to `main` ran on every `source`, so the file could
    not be loaded to test anything.
  * A level this CPU cannot run (v4 without avx512f) must be skipped, not
    attempted: the point of the exercise is to measure, not to SIGILL.
  * `ld.so` only exists on Linux; the portability helper (`file_size`) and
    the "source without a toolchain" path are what keep the harness from
    failing on the first non-GNU host it meets.

  Round 2 (review of the v4/decoder work):
  * the JSON decoder reported `0xfffd` for a malformed `\\uXXXX` and consumed
    a `\\u` prefix before checking the low surrogate: invalid JSON parsed as
    valid data. It now rejects the input and never consumes speculatively.
  * `time_cmd`/`time_bench` re-split command output into "samples", so a
    multi-line `zoder config --validate` produced milliseconds in the hundreds
    of thousands. Samples are one per invocation.
  * the report was written after every per-level binary had been deleted, so
    its `zoder_config_validate` row was missing, and its workload table had a
    separator without a header.

Run: `python3 scripts/tests/cpu-levels-tests.py`
"""

from __future__ import annotations

import json as json_module
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

REPO_ROOT = Path(
    os.environ.get("CPU_LEVELS_REPO_ROOT") or Path(__file__).resolve().parents[2]
)
SCRIPT = REPO_ROOT / "bench" / "cpu-levels" / "run.sh"

PASSES = 0
FAILS = 0
SKIPS = 0


def pass_(msg: str) -> None:
    global PASSES
    PASSES += 1
    print(f"ok    {msg}")


def fail_(msg: str) -> None:
    global FAILS
    FAILS += 1
    print(f"FAIL  {msg}")


def skip_(msg: str) -> None:
    global SKIPS
    SKIPS += 1
    print(f"skip  {msg}")


def have_bash() -> bool:
    return shutil.which("bash") is not None


def read_script() -> str:
    return SCRIPT.read_text(encoding="utf-8")


# ---------------------------------------------------------------------------
# Static shape: the deliverables and the guard rails that keep a run honest.
# ---------------------------------------------------------------------------


def test_script_exists_and_parses() -> None:
    if not SCRIPT.is_file():
        fail_("bench/cpu-levels/run.sh is missing")
        return
    if not os.access(SCRIPT, os.X_OK):
        fail_("bench/cpu-levels/run.sh is not executable")
        return
    pass_("bench/cpu-levels/run.sh exists and is executable")
    if not have_bash():
        skip_("bash not available; syntax check skipped")
        return
    res = subprocess.run(["bash", "-n", str(SCRIPT)], capture_output=True, text=True)
    if res.returncode != 0:
        fail_(f"bash -n failed: {res.stderr.strip()}")
    else:
        pass_("run.sh parses (bash -n)")


def test_measures_all_three_levels() -> None:
    text = read_script()
    for level in ("x86-64-v2", "x86-64-v3", "x86-64-v4"):
        if level not in text:
            fail_(f"run.sh never references {level}")
            return
    pass_("run.sh covers v2, v3 and v4")


def test_no_tmp_scratch() -> None:
    """Every build dir must live in the workspace, never /tmp or a tmpfs."""
    text = read_script()
    offenders = [
        line.strip()
        for line in text.splitlines()
        if "/tmp" in line and not line.lstrip().startswith("#")
    ]
    if offenders:
        fail_(f"run.sh writes to /tmp: {offenders[:3]}")
    else:
        pass_("run.sh never writes under /tmp")
    if "findmnt" not in text or "tmpfs" not in text:
        fail_("run.sh does not reject tmpfs build storage (findmnt check missing)")
    else:
        pass_("run.sh rejects tmpfs build storage via findmnt")


def test_cleans_target_dirs() -> None:
    """Build dirs are deleted, at minimum once per build."""
    text = read_script()
    if "rm -rf \"$tdir\"" not in text:
        fail_("run.sh never removes the per-level target dir")
        return
    pass_("run.sh removes each per-level target dir")


def test_cpu_support_gate() -> None:
    """A level runs only when ld.so advertises it (v4 needs avx512f)."""
    text = read_script()
    if "ld.so --help" not in text:
        fail_("run.sh does not consult ld.so --help for supported levels")
        return
    if "supported" not in text:
        fail_("run.sh does not filter on the supported list")
        return
    pass_("run.sh gates every level on the host's supported list")


def test_rustflags_respect_repo_flags() -> None:
    """The level override must be RUSTFLAGS, not an edit of .cargo/config."""
    text = read_script()
    if "-C target-cpu=$level" not in text and "-C target-cpu=${level}" not in text:
        fail_("run.sh does not pass -C target-cpu=<level>")
        return
    pass_("run.sh passes -C target-cpu=<level> via RUSTFLAGS")


def test_reproducible_sample_size() -> None:
    text = read_script()
    if 'RUNS="${RUNS:-10}"' not in text:
        fail_("run.sh does not default to >=10 runs per workload")
    else:
        pass_("run.sh defaults to 10 runs per workload")


def test_deliverable_ordering_and_table() -> None:
    """The report must carry the required table, % vs v2 and a 5% verdict."""
    text = read_script()
    for token in ("median", "stddev", "vs v2", "5%", "build time", "binary size"):
        if token.lower() not in text.lower():
            fail_(f"run.sh does not report {token!r}")
            return
    pass_("run.sh reports median/stddev/% vs v2/build size and a 5% verdict")


# ---------------------------------------------------------------------------
# Behaviour: source the script and exercise the support filter for real.
# ---------------------------------------------------------------------------


def run_supported_levels(levels: str, ldso_output: str, cpuinfo_flags: str = "") -> str:
    """Load the script's helpers with a fake loader and ask what it supports."""
    fake_bin = REPO_ROOT / ".cpu-levels-testbin"
    fake_bin.mkdir(exist_ok=True)
    stub = fake_bin / "ld.so"
    stub.write_text(f"#!/bin/sh\ncat <<'EOF'\n{ldso_output}EOF\n")
    stub.chmod(0o755)
    try:
        cmd = (
            'log() { :; }; '
            f'source "{SCRIPT}"; '
            "mapfile -t out < <(supported_levels); "
            'printf "%s\\n" "${out[@]}"'
        )
        env = dict(os.environ)
        env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
        env["LEVELS"] = levels
        res = subprocess.run(
            ["bash", "-c", cmd], capture_output=True, text=True, env=env
        )
        return res.stdout.strip()
    finally:
        stub.unlink(missing_ok=True)
        try:
            fake_bin.rmdir()
        except OSError:
            pass


def test_supported_levels_filters_real_loader() -> None:
    if not have_bash():
        skip_("bash not available; helper test skipped")
        return
    if "x86-64-v2" not in read_script():
        fail_("run.sh has no supported_levels helper to test")
        return
    # This host's loader: v3 and v2 supported, v4 present but unsupported.
    ldso = (
        "This program interpreter self-identifies as: /lib64/ld-linux-x86-64.so.2\n"
        "  x86-64-v4\n"
        "  x86-64-v3 (supported, searched)\n"
        "  x86-64-v2 (supported, searched)\n"
    )
    got = run_supported_levels("x86-64-v2 x86-64-v3 x86-64-v4", ldso).split()
    if got != ["x86-64-v2", "x86-64-v3"]:
        fail_(f"expected v2+v3 on a non-avx512 loader, got {got}")
    else:
        pass_("supported_levels keeps v2+v3 and drops unsupported v4")


def test_supported_levels_all_supported() -> None:
    if not have_bash():
        skip_("bash not available; helper test skipped")
        return
    if "x86-64-v2" not in read_script():
        return
    ldso = (
        "  x86-64-v4 (supported, searched)\n"
        "  x86-64-v3 (supported, searched)\n"
        "  x86-64-v2 (supported, searched)\n"
    )
    got = run_supported_levels("x86-64-v2 x86-64-v3 x86-64-v4", ldso).split()
    if got != ["x86-64-v2", "x86-64-v3", "x86-64-v4"]:
        fail_(f"expected all three levels on an avx512 loader, got {got}")
    else:
        pass_("supported_levels keeps all three when the loader allows them")


def test_supported_levels_rejects_the_wiping_declaration() -> None:
    """The old `local supported=() l` form re-declared the array and emptied it.

    Guard the exact shape that made the harness report no levels at all: a
    declaration of `supported` after the accumulating loop must not exist.
    """
    text = read_script()
    start = text.find("supported_levels() {")
    if start < 0:
        fail_("run.sh has no supported_levels helper")
        return
    body = text[start : text.find("\n}\n", start)]
    if "local supported=() l" in body:
        fail_("supported_levels uses the self-wiping `local supported=() l` form")
        return
    pass_("supported_levels does not re-declare (and wipe) the array")


def test_supported_levels_loop_splits_levels() -> None:
    """`$LEVELS` must be word-split so every level is examined."""
    text = read_script()
    start = text.find("supported_levels() {")
    body = text[start : text.find("\n}\n", start)] if start >= 0 else ""
    if 'for l in "$LEVELS"' in body:
        fail_('supported_levels iterates "$LEVELS" as one un-split string')
        return
    if "for l in $LEVELS" not in body:
        fail_("supported_levels does not iterate over $LEVELS")
        return
    pass_("supported_levels word-splits $LEVELS")


def test_supported_levels_none() -> None:
    """A loader that supports nothing must yield an empty list, not a crash."""
    if not have_bash():
        skip_("bash not available; helper test skipped")
        return
    if "x86-64-v2" not in read_script():
        return
    got = run_supported_levels("x86-64-v3", "  x86-64-v4\n")
    if got:
        fail_(f"expected no supported levels, got {got!r}")
    else:
        pass_("supported_levels yields nothing when the host supports nothing")


def test_source_does_not_run_main() -> None:
    """Sourcing must load helpers without kicking off a build."""
    if not have_bash():
        skip_("bash not available; source test skipped")
        return
    res = subprocess.run(
        ["bash", "-c", f'source "{SCRIPT}"; declare -F supported_levels >/dev/null'],
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        fail_(f"sourcing run.sh failed: {res.stderr.strip()[:200]}")
    else:
        pass_("sourcing run.sh loads helpers without running main")



MICRO = REPO_ROOT / "bench" / "cpu-levels" / "micro_bench.rs"


def rustc() -> str | None:
    """The pinned toolchain's rustc, whether or not the shims are on PATH."""
    found = shutil.which("rustc")
    if found:
        return found
    home = Path.home() / ".rustup" / "toolchains"
    if home.is_dir():
        for tc in sorted(home.iterdir(), reverse=True):
            cand = tc / "bin" / "rustc"
            if cand.is_file():
                return str(cand)
    return None


def build_micro() -> str | None:
    """Compile micro_bench.rs at the baseline level; None when no rustc."""
    rc = rustc()
    if rc is None:
        return None
    out = Path(tempfile.mkdtemp(prefix="micro-bench-"))
    binpath = out / "micro_bench"
    res = subprocess.run(
        [
            rc,
            "--edition",
            "2021",
            "-O",
            "-C",
            "target-cpu=x86-64-v2",
            str(MICRO),
            "-o",
            str(binpath),
        ],
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        fail_(f"micro_bench.rs failed to compile: {res.stderr.strip()[:300]}")
        return None
    return str(binpath)


def micro_stdout(binary: str, work: str, fixture: Path, iters: str = "1") -> str:
    """Run one workload and return its checksum field (the first number).

    The benchmark prints `<checksum> <median-ns>`; `tokens` used to be
    documented without being implemented, so every workload is exercised
    here rather than only the ones that happened to exist.
    """
    res = subprocess.run(
        [binary, work, str(fixture), iters], capture_output=True, text=True
    )
    if res.returncode != 0:
        fail_(f"micro_bench {work} failed: {res.stderr.strip()[:200]}")
        return ""
    return res.stdout.split()[0] if res.stdout.split() else ""


def test_micro_bench_source_present() -> None:
    if not MICRO.is_file():
        fail_("bench/cpu-levels/micro_bench.rs is missing")
    else:
        pass_("bench/cpu-levels/micro_bench.rs exists")


def test_micro_bench_no_external_crates() -> None:
    """A stdlib-only benchmark measures codegen, not a dependency graph."""
    if not MICRO.is_file():
        return
    text = MICRO.read_text(encoding="utf-8")
    if "extern crate" in text or "use serde" in text:
        fail_("micro_bench.rs pulls in external crates")
    else:
        pass_("micro_bench.rs uses the standard library only")


def test_micro_bench_token_accounting_matches_python() -> None:
    """`tokens` must agree with an independent byte/4 estimate."""
    if not MICRO.is_file():
        return
    binary = build_micro()
    if binary is None:
        skip_("no usable rustc; micro_bench token test skipped")
        return
    fixture = Path(tempfile.mkdtemp(prefix="micro-input-")) / "t.json"
    # A tiny transcript with an escape and a multi-byte char (em dash).
    fixture.write_text(
        '{"turns":[{"role":"tool","source":"a.rs","content":"hi \u2014 there"},'
        '{"role":"assistant","content":"ok"}]}',
        encoding="utf-8",
    )
    try:
        payload = json_module.loads(fixture.read_text(encoding="utf-8"))
        expected = sum(
            (len(t["content"].encode("utf-8")) + 3) // 4 for t in payload["turns"]
        )
        got = micro_stdout(binary, "tokens", fixture)
        if not got:
            return
        if int(got) != expected:
            fail_(f"token accounting {got} != python {expected}")
        else:
            pass_("micro_bench token accounting matches python byte/4")
    finally:
        shutil.rmtree(fixture.parent, ignore_errors=True)
        shutil.rmtree(Path(binary).parent, ignore_errors=True)


def test_micro_bench_is_deterministic() -> None:
    if not MICRO.is_file():
        return
    binary = build_micro()
    if binary is None:
        skip_("no usable rustc; micro_bench determinism test skipped")
        return
    fixture = Path(tempfile.mkdtemp(prefix="micro-input-")) / "t.json"
    fixture.write_text(
        '{"turns":[{"role":"tool","source":"a.rs","content":"diff --git a/x b/x\\nTODO"}]}',
        encoding="utf-8",
    )
    try:
        works = ("digest", "elide", "tokens", "hash")
        runs = [micro_stdout(binary, work, fixture) for work in works]
        again = [micro_stdout(binary, work, fixture) for work in works]
        if not all(runs):
            return
        if runs != again:
            fail_(f"micro_bench is not deterministic: {runs} vs {again}")
        else:
            pass_("micro_bench output is deterministic across runs")
    finally:
        shutil.rmtree(fixture.parent, ignore_errors=True)
        shutil.rmtree(Path(binary).parent, ignore_errors=True)


# ---------------------------------------------------------------------------
# Round 2: the JSON decoder, the sample capture and the report plumbing.
# ---------------------------------------------------------------------------

# Every one of these is invalid JSON in a way the old decoder accepted by
# substituting U+FFFD or by consuming bytes it had not validated.
INVALID_FIXTURES = {
    "malformed \\uXXXX hex": '{"turns":[{"content":"a\\u12G4b"}]}',
    "truncated \\uXXXX": '{"turns":[{"content":"a\\u12"}]}',
    "malformed low surrogate": '{"turns":[{"content":"\\ud800\\uZZZZ"}]}',
    "high surrogate alone": '{"turns":[{"content":"\\ud800 ok"}]}',
    "high surrogate at end": '{"turns":[{"content":"\\ud800"}]}',
    "unpaired low surrogate": '{"turns":[{"content":"\\udc00"}]}',
    "unknown escape": '{"turns":[{"content":"\\q"}]}',
    "trailing data": '{"turns":[]}garbage',
    "no turns key": '{"nope":[]}',
    "unterminated array": '{"turns":[{"content":"x"}',
}


def run_micro(binary: str, work: str, text: str) -> subprocess.CompletedProcess:
    fixture = Path(tempfile.mkdtemp(prefix="micro-input-")) / "t.json"
    fixture.write_text(text, encoding="utf-8")
    try:
        return subprocess.run(
            [binary, work, str(fixture)], capture_output=True, text=True
        )
    finally:
        shutil.rmtree(fixture.parent, ignore_errors=True)


def test_micro_bench_rejects_invalid_json() -> None:
    """Invalid JSON must be a parse error, never a replacement character."""
    if not MICRO.is_file():
        return
    binary = build_micro()
    if binary is None:
        skip_("no usable rustc; invalid-JSON test skipped")
        return
    try:
        accepted = []
        for name, text in INVALID_FIXTURES.items():
            res = run_micro(binary, "digest", text)
            if res.returncode == 0:
                accepted.append(name)
        if accepted:
            fail_(f"micro_bench accepted invalid JSON: {accepted}")
        else:
            pass_("micro_bench rejects malformed \\u escapes, surrogates and structure")
    finally:
        shutil.rmtree(Path(binary).parent, ignore_errors=True)


def test_micro_bench_decodes_valid_escapes() -> None:
    """Escapes that are valid still decode: quotes, backslashes, pairs."""
    if not MICRO.is_file():
        return
    binary = build_micro()
    if binary is None:
        skip_("no usable rustc; escape test skipped")
        return
    try:
        # `tokens` counts ceil(bytes/4) over the decoded content, so the
        # checksum is a direct read-out of what the decoder produced.
        text = (
            '{"turns":[{"content":"\\"q\\" \\\\ \\ud83e\\udd80 \\u2014"}]}'
        )
        content = '"q" \\ \U0001f980 \u2014'
        expected = (len(content.encode("utf-8")) + 3) // 4
        got = micro_stdout(binary, "tokens", _fixture(text))
        if not got:
            return
        if int(got) != expected:
            fail_(f"decoded content is {got} tokens, python says {expected}")
        else:
            pass_("micro_bench decodes quotes, backslashes and surrogate pairs")
    finally:
        shutil.rmtree(Path(binary).parent, ignore_errors=True)


def _fixture(text: str) -> Path:
    path = Path(tempfile.mkdtemp(prefix="micro-input-")) / "t.json"
    path.write_text(text, encoding="utf-8")
    return path


def test_time_cmd_does_not_resplit_output() -> None:
    """A multi-line command output is one sample, not one sample per line."""
    if not have_bash():
        skip_("bash not available; sample-capture test skipped")
        return
    # A fake workload that prints three lines per run: the sample must be
    # the timing of the invocation, never one entry per printed line.
    cmd = " ".join(
        [
            "log() { :; }; ",
            f'source "{SCRIPT}"; ',
            'OUT=$(mktemp -d); LOG_DIR="$OUT"; ',
            # The fake command prints three lines; redirect only that call.
            """time_cmd wl x86-64-v2 2 -- sh -c "printf 'a\\nb\\nc\\n'" | """
            """while IFS= read -r s; do echo "S:${s%%[0-9]*}"; done""",
        ]
    )
    res = subprocess.run(["bash", "-c", cmd], capture_output=True, text=True)
    lines = [l[2:] for l in res.stdout.splitlines() if l.startswith("S:")]
    if len(lines) != 2:
        fail_(f"expected 2 samples (one per rep), got {len(lines)}: {res.stdout!r}")
        return
    if any(l.strip() and not l.strip().isdigit() for l in lines):
        fail_(f"sample values are not timings: {lines}")
        return
    pass_("time_cmd emits one sample per invocation, not one per output line")


def test_failed_workload_is_reported() -> None:
    """A workload that always fails must record a failure, not pass silently."""
    if not have_bash():
        skip_("bash not available; failure test skipped")
        return
    script = (
        'log() { :; }; '
        f'source "{SCRIPT}"; '
        'OUT=$(mktemp -d); LOG_DIR="$OUT"; '
        # The `|| rc=$?` keeps `set -e` (inside run.sh) from ending the shell
        # on time_cmd's expected non-zero status.
        'time_cmd wl x86-64-v2 2 -- sh -c "exit 3" >/dev/null 2>&1 || rc=$?; '
        'printf "rc=%s\\n" "${rc:-0}"; cat "$OUT/failures.tsv"'
    )
    res = subprocess.run(["bash", "-c", script], capture_output=True, text=True)
    out = res.stdout
    if "rc=1" not in out:
        fail_(f"a failed workload did not report failure: {out!r}")
        return
    if "wl" not in out or "x86-64-v2" not in out:
        fail_(f"failure was not recorded per workload/level: {out!r}")
        return
    pass_("an always-failing workload returns non-zero and records the failure")


def test_build_one_keeps_its_binaries() -> None:
    """The report re-runs the binaries, so build_one cannot delete them."""
    text = read_script()
    start = text.find("build_one() {")
    if start < 0:
        fail_("run.sh has no build_one helper")
        return
    body = text[start : text.find("\n}\n", start)]
    if "rm -f" in body or "rm -rf \"$WORKDIR\"" in body:
        fail_("build_one deletes the per-level binaries before the report runs")
        return
    if 'cp "$tdir/release/$bin_rel" "$WORKDIR/bin-$tag"' not in body:
        fail_("build_one does not keep the built binary in $WORKDIR")
        return
    pass_("build_one keeps the per-level binaries for the report")


def test_no_gnu_only_stat_or_date() -> None:
    """`stat -c` and `date +%N` do not exist on BSD/macOS."""
    text = read_script()
    offenders = [
        line.strip()
        for line in text.splitlines()
        if not line.lstrip().startswith("#")
        and ('stat -c %s "$' in line or "date +%s%N" in line)
    ]
    if offenders:
        fail_(f"run.sh uses a GNU-only utility: {offenders[:3]}")
    else:
        pass_("run.sh does not depend on `stat -c` or `date +%s%N`")


def test_source_without_toolchain() -> None:
    """Sourcing the helpers must not require cargo/rustc (no exit at load)."""
    if not have_bash():
        skip_("bash not available; source test skipped")
        return
    res = subprocess.run(
        ["bash", "-c", f'source "{SCRIPT}"; declare -F build_one >/dev/null'],
        capture_output=True,
        text=True,
        env={"PATH": "/usr/bin:/bin", "HOME": "/nonexistent"},
    )
    if res.returncode != 0:
        fail_(f"sourcing run.sh without a toolchain failed: {res.stderr.strip()[:200]}")
    else:
        pass_("sourcing run.sh works without a Rust toolchain")


def test_report_has_table_header() -> None:
    """A markdown table with a separator and no header renders as text."""
    text = read_script()
    if 'p("| workload | level | samples | median | stddev | vs v2 |")' not in text:
        fail_("run.sh's workload table has no header row")
        return
    if 'p("|---|---|---|---|---|---|")' not in text:
        fail_("run.sh's workload table has no separator row")
        return
    pass_("run.sh emits a workload table with a header and separator")


def test_build_time_delta_sign_is_documented() -> None:
    """The build table must not label a slower build as 'faster'."""
    text = read_script()
    if 'p("| repo | level | build time | binary size | vs v2 (build time) |")' not in text:
        fail_("run.sh's build table header changed; check the delta sign")
        return
    if "return (cur[0] - base[0]) / base[0] * 100.0" not in text:
        fail_("build-time delta is not (higher - baseline) / baseline")
        return
    pass_("run.sh states the build-time delta as a change in build time")


def test_fixture_builder_checked_before_use() -> None:
    """A missing pack-json.py must fail with its path, not a python traceback."""
    text = read_script()
    if 'fixture builder missing' not in text:
        fail_("prepare_inputs does not check for pack-json.py")
    else:
        pass_("prepare_inputs checks the fixture builder exists")


def test_main_initialises_before_use() -> None:
    """main() must detect the toolchain and create its scratch dirs first.

    A regression here is invisible until the first real build: `$CARGO` and
    `$RUSTC` expand to nothing under `set -u`, and the first timing log has
    nowhere to go. Check the order of the statements in main()'s body.
    """
    text = read_script()
    start = text.find("\nmain() {")
    if start < 0:
        fail_("run.sh has no main() function")
        return
    body = text[start : text.find("\n}\n", start)]
    required = [
        ("detect_toolchain (sets CARGO/RUSTC/PATH)", "detect_toolchain"),
        ('mkdir -p "$WORKDIR" "$LOG_DIR"', 'mkdir -p "$WORKDIR" "$LOG_DIR"'),
    ]
    positions = {}
    for label, needle in required:
        at = body.find(needle)
        if at < 0:
            fail_(f"main() never runs {label}")
            return
        positions[label] = at
    if positions["detect_toolchain (sets CARGO/RUSTC/PATH)"] > body.find(
        "prepare_inputs"
    ):
        fail_("main() prepares inputs before detecting the toolchain")
        return
    if positions['mkdir -p "$WORKDIR" "$LOG_DIR"'] > body.find("build_one"):
        fail_("main() creates WORKDIR/LOG_DIR too late (after build_one)")
        return
    # The build/timing paths expand $CARGO / $RUSTC long before main() runs:
    # build_one and build_micro_bench are definitions, never executed at load,
    # so the call in main() is what populates them.
    for var, fn in (("$CARGO", "build_one"), ("$RUSTC", "build_micro_bench")):
        user_start = text.find(f"\n{fn}() {{") if fn != "build_one" else text.find("build_one() {")
        user_end = text.find("\n}\n", user_start)
        if user_start < 0 or var not in text[user_start:user_end]:
            fail_(f"{fn} does not actually use {var}; check the toolchain wiring")
            return
    pass_("main() detects the toolchain and creates WORKDIR/LOG_DIR before use")


def test_main_rejects_tmpfs_workdir() -> None:
    """Timing and size numbers are meaningless on RAM-backed storage."""
    text = read_script()
    start = text.find("\nmain() {")
    body = text[start : text.find("\n}\n", start)] if start >= 0 else ""
    if "findmnt" not in body or "tmpfs" not in body:
        fail_("main() no longer runs the live findmnt tmpfs check")
        return
    if not body.find("findmnt") < body.find("prepare_inputs"):
        fail_("the tmpfs check runs after work has already started")
        return
    pass_("main() aborts when WORKDIR is on tmpfs, before any build")


def test_helpers_are_defined_before_main() -> None:
    """Every helper main() and build_one() call must exist in the file."""
    text = read_script()
    defined = {
        line.split("(")[0].strip()
        for line in text.splitlines()
        if line and not line[0].isspace() and "() {" in line
    }
    for needed in ("now_ms", "file_size", "human_size", "ms_to_secs", "log", "die"):
        if needed not in defined:
            fail_(f"run.sh is missing the {needed}() helper")
            return
    pass_("run.sh defines every helper its build and timing paths call")


def main() -> int:
    if not SCRIPT.is_file():
        fail_("bench/cpu-levels/run.sh is missing")
    else:
        for fn in (
            test_script_exists_and_parses,
            test_measures_all_three_levels,
            test_no_tmp_scratch,
            test_cleans_target_dirs,
            test_cpu_support_gate,
            test_rustflags_respect_repo_flags,
            test_reproducible_sample_size,
            test_deliverable_ordering_and_table,
            test_supported_levels_filters_real_loader,
            test_supported_levels_all_supported,
            test_supported_levels_rejects_the_wiping_declaration,
            test_supported_levels_loop_splits_levels,
            test_supported_levels_none,
            test_source_does_not_run_main,
            test_micro_bench_source_present,
            test_micro_bench_no_external_crates,
            test_micro_bench_token_accounting_matches_python,
            test_micro_bench_is_deterministic,
            test_micro_bench_rejects_invalid_json,
            test_micro_bench_decodes_valid_escapes,
            test_time_cmd_does_not_resplit_output,
            test_failed_workload_is_reported,
            test_build_one_keeps_its_binaries,
            test_no_gnu_only_stat_or_date,
            test_source_without_toolchain,
            test_report_has_table_header,
            test_build_time_delta_sign_is_documented,
            test_fixture_builder_checked_before_use,
            test_main_initialises_before_use,
            test_main_rejects_tmpfs_workdir,
            test_helpers_are_defined_before_main,
        ):
            fn()
    print(f"\n{PASSES} passed, {FAILS} failed, {SKIPS} skipped")
    return 1 if FAILS else 0


if __name__ == "__main__":
    raise SystemExit(main())
