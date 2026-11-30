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
        res = subprocess.run(
            [binary, "tokens", str(fixture)], capture_output=True, text=True
        )
        got = int(res.stdout.strip())
        if got != expected:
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
        '{"turns":[{"role":"tool","source":"a.rs","content":"diff --git a/x b/x\nTODO"}]}',
        encoding="utf-8",
    )
    try:
        runs = [
            subprocess.run(
                [binary, work, str(fixture)], capture_output=True, text=True
            ).stdout.strip()
            for work in ("digest", "elide", "tokens", "hash")
        ]
        again = [
            subprocess.run(
                [binary, work, str(fixture)], capture_output=True, text=True
            ).stdout.strip()
            for work in ("digest", "elide", "tokens", "hash")
        ]
        if runs != again:
            fail_(f"micro_bench is not deterministic: {runs} vs {again}")
        else:
            pass_("micro_bench output is deterministic across runs")
    finally:
        shutil.rmtree(fixture.parent, ignore_errors=True)
        shutil.rmtree(Path(binary).parent, ignore_errors=True)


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
        ):
            fn()
    print(f"\n{PASSES} passed, {FAILS} failed, {SKIPS} skipped")
    return 1 if FAILS else 0


if __name__ == "__main__":
    raise SystemExit(main())
