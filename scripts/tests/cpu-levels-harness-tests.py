#!/usr/bin/env python3
"""Regression tests for the CPU-level benchmark harness (bench/cpu-levels).

The harness exists to answer one question honestly: does building zoder (or
zeroclaw) for a higher x86-64 level actually run faster? A harness that cannot
detect the effect it measures is worse than no harness, because its "no
difference" answer would be indistinguishable from a bug. These tests pin
exactly that capability, using the same deterministic probes the report uses:

  * ``probe_ctz``  — scalar bit-twiddling whose codegen is identical at every
    level (the noise baseline: two builds of it should measure the same);
  * ``probe_hash`` — a small auto-vectorizable accumulate loop (SSE2 at v2,
    AVX2 at v3). The v3 build must be materially faster than the v2 build.

The core assertion is *relative*: probe_hash time per unit of probe_ctz time
must be lower for the v3 build than for the v2 build on a CPU that supports
v3. It holds on any host fast enough to run two small binaries, needs no
privileges beyond rustc, and is the property the report's numbers rely on.

The tests also pin the parts of the pipeline that fail silently rather than
loudly: the level override must *append to* (not replace) a repo's existing
rustflags, the host-capability parser must only admit levels the CPU reports,
and all shipped artifacts must stay the measurement's only outcomes.

Run: ``python3 scripts/tests/cpu-levels-harness-tests.py``
Exit: 0 when every test passes, 1 on any failure.
"""

from __future__ import annotations

import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(
    os.environ.get("CPU_LEVELS_REPO_ROOT") or Path(__file__).resolve().parents[2]
)
HARNESS_DIR = REPO_ROOT / "bench" / "cpu-levels" / "harness" / "zeroscan"
RUN_SH = REPO_ROOT / "bench" / "cpu-levels" / "run.sh"
REPORT_PY = REPO_ROOT / "bench" / "cpu-levels" / "report.py"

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


def _scratch() -> Path:
    """Scratch dir inside the job workspace (never /tmp or a tmpfs)."""
    root = Path(
        os.environ.get("CPU_LEVELS_TEST_DIR") or (REPO_ROOT / ".tmp-cpu-levels")
    )
    root.mkdir(parents=True, exist_ok=True)
    return Path(tempfile.mkdtemp(prefix="cpu-levels-", dir=str(root)))


def _cargo() -> str | None:
    found = shutil.which("cargo")
    if found:
        return found
    fallback = Path.home() / ".cargo" / "bin" / "cargo"
    return str(fallback) if fallback.is_file() else None


def _supported_levels() -> list[str]:
    """Levels this CPU reports as supported (same logic run.sh uses)."""
    flags = ""
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("flags"):
                flags = line
                break
    except OSError:
        return []
    levels = []
    if "sse4_2" in flags:
        levels.append("v2")
    if "avx2" in flags:
        levels.append("v3")
    if "avx512f" in flags:
        levels.append("v4")
    return levels


def _supported_levels_ldso() -> list[str]:
    """Levels `ld.so --help` advertises as supported (the run.sh source)."""
    for ldso in ("ld.so", "/lib64/ld-linux-x86-64.so.2", "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"):
        exe = shutil.which(ldso) if "/" not in ldso else ldso
        if not exe or not Path(str(exe)).exists():
            continue
        try:
            proc = subprocess.run(
                [str(exe), "--help"],
                capture_output=True, text=True, timeout=30, check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            continue
        found = re.findall(r"x86-64-(v\d)\s+\(supported", proc.stdout + proc.stderr)
        if found:
            return sorted(set(found), key=lambda v: int(v.lstrip("v")))
    return []


# --- harness probe: the positive control ------------------------------------


def _build_harness(cargo: str, level: str, workdir: Path) -> Path | None:
    tdir = workdir / f"target-{level}"
    env = dict(os.environ, RUSTFLAGS=f"-C target-cpu=x86-64-{level}")
    cmd = [
        cargo,
        "build",
        "--release",
        "--manifest-path",
        str(HARNESS_DIR / "Cargo.toml"),
        "--target-dir",
        str(tdir),
    ]
    proc = subprocess.run(
        cmd, capture_output=True, text=True, timeout=600, env=env, check=False
    )
    if proc.returncode != 0:
        fail_(f"harness failed to build for x86-64-{level}: {proc.stderr.strip()[-400:]}")
        return None
    binary = tdir / "release" / "zeroscan"
    return binary if binary.is_file() else None


def _time_probes(binary: Path, workdir: Path, runs: int = 15) -> dict[str, float] | None:
    """Median microseconds per probe, from the harness's own --probe mode."""
    samples: dict[str, list[float]] = {}
    for _ in range(runs):
        proc = subprocess.run(
            [str(binary), str(workdir), str(workdir / "wd"), "--probe"],
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
        if proc.returncode != 0:
            fail_(f"probe run failed: {proc.stderr.strip()[-400:]}")
            return None
        for line in proc.stdout.splitlines():
            parts = line.split()
            if len(parts) == 4 and parts[0] == "timed":
                samples.setdefault(parts[1], []).append(float(parts[2]))
    out = {}
    for name, values in samples.items():
        values.sort()
        out[name] = values[len(values) // 2]
    return out


def test_harness_detects_isa_effect() -> None:
    """The regression: the harness must show the ISA effect it claims to measure.

    On a host with v3, the v3 build's probe_hash must be measurably faster
    than the v2 build's, *relative to* probe_ctz (which is meant to be
    unchanged) so machine noise cancels. On a v2-only host there is nothing
    to compare, and the test skips explicitly.
    """
    levels = _supported_levels()
    if "v3" not in levels:
        skip_("CPU lacks AVX2: no v3 build to compare against v2")
        return
    cargo = _cargo()
    if cargo is None:
        skip_("cargo not available: probe builds skipped")
        return
    if not HARNESS_DIR.joinpath("Cargo.toml").is_file():
        fail_(f"harness manifest missing at {HARNESS_DIR}")
        return

    workdir = _scratch()
    try:
        v2 = _build_harness(cargo, "v2", workdir)
        v3 = _build_harness(cargo, "v3", workdir)
        if v2 is None or v3 is None:
            return
        t2 = _time_probes(v2, workdir)
        t3 = _time_probes(v3, workdir)
        if not t2 or not t3:
            fail_("probe timing returned no samples")
            return
        for name in ("probe_ctz", "probe_hash"):
            if name not in t2 or name not in t3:
                fail_(f"probe {name} missing from timing output")
                return

        # Ratio: ISA-sensitive work per unit of the level-insensitive probe.
        if not t2["probe_ctz"] or not t3["probe_ctz"]:
            skip_("probe_ctz timing was zero; cannot form a stable ratio")
            return
        ratio_v2 = t2["probe_hash"] / t2["probe_ctz"]
        ratio_v3 = t3["probe_hash"] / t3["probe_ctz"]
        if not ratio_v2:
            skip_("probe ratio v2 was zero; cannot compute a percentage gain")
            return
        gain = (ratio_v2 - ratio_v3) / ratio_v2 * 100.0
        detail = (
            f"probe_hash/probe_ctz ratio v2={ratio_v2:.4f} v3={ratio_v3:.4f} "
            f"({gain:+.1f}% faster)"
        )
        if gain > 10.0:
            pass_(f"v3 build is materially faster on the ISA-sensitive probe ({detail})")
        else:
            fail_(
                "harness cannot see the AVX2 codegen effect it exists to measure "
                f"({detail}; expected >10% from v2 to v3)"
            )
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


# --- host capability parsing ------------------------------------------------


def test_host_levels_parser_matches_ldso() -> None:
    """run.sh's feature fallback and ld.so must agree on which levels exist."""
    from_flags = _supported_levels()
    from_ldso = _supported_levels_ldso()
    if not from_ldso:
        skip_("ld.so --help printed no 'supported' lines to compare against")
        return
    if from_flags != from_ldso:
        fail_(
            "/proc/cpuinfo features and ld.so disagree on supported levels: "
            f"flags={from_flags} ld.so={from_ldso}"
        )
    else:
        pass_(f"host supports {', '.join('x86-64-' + v for v in from_ldso)} (flags and ld.so agree)")


def test_run_sh_guardrails() -> None:
    """The driver must keep the safeguards that make the numbers trustworthy."""
    if not RUN_SH.is_file():
        fail_("bench/cpu-levels/run.sh is missing")
        return
    text = RUN_SH.read_text()
    checks = {
        "refuses a tmpfs workdir": "tmpfs|ramfs) die" in text,
        "checks supported levels before running": "SUPPORTED" in text and "ld.so --help" in text,
        "appends the level override to repo flags": "-C target-cpu=x86-64-$level" in text,
        "drops an existing target-cpu pin from repo flags": "target-cpu=" in text,
        "deletes target/ trees": "deleting target/ trees" in text,
    }
    for label, ok in checks.items():
        if ok:
            pass_(f"run.sh {label}")
        else:
            fail_(f"run.sh does not {label}")
    # The override must be a separate -C pair appended after the repo flags,
    # never a replacement of the whole rustflags string. Only the REPOSITORY
    # builds matter here; the standalone harness (a tiny dependency-free
    # crate) is legitimately built with just the level flag.
    repo_build_lines = [
        line for line in text.splitlines()
        if "cargo build" in line and "zeroscan" not in line
    ]
    if any(re.search(r'RUSTFLAGS="-C target-cpu', line) for line in repo_build_lines):
        fail_("run.sh replaces RUSTFLAGS instead of appending the level override")
    else:
        pass_("run.sh appends the level override (repo rustflags preserved)")


def test_report_renderer() -> None:
    """report.py must turn measurements into the required table + conclusion."""
    if not REPORT_PY.is_file():
        fail_("bench/cpu-levels/report.py is missing")
        return
    workdir = _scratch()
    try:
        timings = workdir / "timings.tsv"
        timings.write_text(
            "zoder:scan\tv2\t100.0\t1.0\n"
            "zoder:scan\tv3\t90.0\t1.0\n"
            "zoder:scan\tv4\t89.0\t1.0\n"
            "zoder:pack\tv2\t50.0\t0.5\n"
            "zoder:pack\tv3\t49.5\t0.5\n"
            "zoder:pack\tv4\t49.0\t0.5\n"
        )
        builds = workdir / "builds.tsv"
        builds.write_text(
            "zoder\tzoder-x86-64-v2\t60.0\t1000\tlog\n"
            "zoder\tzoder-x86-64-v3\t61.0\t1010\tlog\n"
            "zoder\tzoder-x86-64-v4\t62.0\t1020\tlog\n"
        )
        digests = workdir / "digests.txt"
        digests.write_text("== v2\nscan 1 abc\n")
        out = workdir / "report.md"
        js = workdir / "results.json"
        proc = subprocess.run(
            [
                sys.executable,
                str(REPORT_PY),
                "--timings", str(timings),
                "--builds", str(builds),
                "--digests", str(digests),
                "--host", "test-host",
                "--stamp", "20260101",
                "--levels", "v2 v3 v4",
                "--runs", "10",
                "--out", str(out),
                "--json", str(js),
            ],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        if proc.returncode != 0:
            fail_(f"report.py failed on fixture data: {proc.stderr.strip()[-400:]}")
            return
        md = out.read_text()
        for needle, label in (
            ("| zoder:scan |", "per-workload rows"),
            ("-10.0%", "v3 delta vs v2 computed"),
            ("-11.0%", "v4 delta vs v2 computed"),
            ("## Conclusion", "conclusion section"),
            ("Faster by ≥5%", ">5% gain is called out"),
        ):
            if needle in md:
                pass_(f"report.py renders {label}")
            else:
                fail_(f"report.py does not render {label} (missing {needle!r})")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


def test_report_bottom_line_only_counts_gains() -> None:
    """A pure regression must not be reported as a >5% win.

    Regression for the previous report.py bug: ``any_exceeds`` used
    ``abs(pct_vs_base) >= 5.0``, so a workload that got *slower* at a higher
    level flipped the Bottom line to "moves by >5%", reading like a benefit.
    With only regressions present the bottom line must say nothing got faster.
    """
    if not REPORT_PY.is_file():
        fail_("bench/cpu-levels/report.py is missing")
        return
    workdir = _scratch()
    try:
        timings = workdir / "timings.tsv"
        # v3/v4 are SLOWER than v2 (positive pct_vs_base == slower).
        timings.write_text(
            "zoder:scan\tv2\t100.0\t1.0\n"
            "zoder:scan\tv3\t120.0\t1.0\n"
            "zoder:scan\tv4\t125.0\t1.0\n"
        )
        builds = workdir / "builds.tsv"
        builds.write_text(
            "zoder\tzoder-x86-64-v2\t60.0\t1000\tlog\n"
            "zoder\tzoder-x86-64-v3\t61.0\t1010\tlog\n"
            "zoder\tzoder-x86-64-v4\t62.0\t1020\tlog\n"
        )
        digests = workdir / "digests.txt"
        digests.write_text("== v2\nfiles=1 diff_bytes=2\n")
        out = workdir / "report.md"
        js = workdir / "results.json"
        proc = subprocess.run(
            [
                sys.executable, str(REPORT_PY),
                "--timings", str(timings),
                "--builds", str(builds),
                "--digests", str(digests),
                "--host", "test-host",
                "--stamp", "20260101",
                "--levels", "v2 v3 v4",
                "--runs", "10",
                "--out", str(out),
                "--json", str(js),
            ],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        if proc.returncode != 0:
            fail_(f"report.py failed on regression fixture: {proc.stderr.strip()[-400:]}")
            return
        md = out.read_text()
        bottom = next(
            (ln for ln in md.splitlines() if ln.startswith("**Bottom line:**")), ""
        )
        if not bottom:
            fail_("report.py emitted no Bottom line")
            return
        if "at least one zoder workload is >5% faster" in bottom or "moves by >5%" in bottom:
            fail_(f"Bottom line claims a win from a pure regression: {bottom!r}")
            return
        if "no zoder workload is >5% faster" not in bottom:
            fail_(f"Bottom line did not state no gain: {bottom!r}")
            return
        pass_("Bottom line ignores regressions and reports no gain")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


def test_report_tolerates_missing_level() -> None:
    """A workload missing a level must not raise KeyError in the conclusion."""
    if not REPORT_PY.is_file():
        fail_("bench/cpu-levels/report.py is missing")
        return
    workdir = _scratch()
    try:
        timings = workdir / "timings.tsv"
        # zoder:pack has no v4 row at all.
        timings.write_text(
            "zoder:scan\tv2\t100.0\t1.0\n"
            "zoder:scan\tv3\t95.0\t1.0\n"
            "zoder:scan\tv4\t94.0\t1.0\n"
            "zoder:pack\tv2\t50.0\t0.5\n"
            "zoder:pack\tv3\t49.0\t0.5\n"
        )
        builds = workdir / "builds.tsv"
        builds.write_text("zoder\tzoder-x86-64-v2\t60.0\t1000\tlog\n")
        digests = workdir / "digests.txt"
        digests.write_text("== v2\nfiles=1 diff_bytes=2\n")
        out = workdir / "report.md"
        js = workdir / "results.json"
        proc = subprocess.run(
            [
                sys.executable, str(REPORT_PY),
                "--timings", str(timings),
                "--builds", str(builds),
                "--digests", str(digests),
                "--host", "test-host",
                "--stamp", "20260101",
                "--levels", "v2 v3 v4",
                "--runs", "10",
                "--out", str(out),
                "--json", str(js),
            ],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        if proc.returncode != 0:
            fail_(f"report.py raised on a workload missing v4: {proc.stderr.strip()[-400:]}")
            return
        pass_("report.py tolerates a workload with no row for one level")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


def test_level_rustflags_strips_target_cpu_pair() -> None:
    """level_rustflags must drop a pinned -C target-cpu and keep other -C pairs.

    Regression for the run.sh bug where a "-C target-cpu=..." pair was split,
    leaving a dangling "-C" and breaking the build.
    """
    run_sh = REPO_ROOT / "bench" / "cpu-levels" / "run.sh"
    if not run_sh.is_file():
        fail_("bench/cpu-levels/run.sh is missing")
        return
    if not shutil.which("bash"):
        skip_("bash unavailable")
        return
    workdir = _scratch()
    try:
        repo = workdir / "fakerepo"
        (repo / ".cargo").mkdir(parents=True)
        (repo / ".cargo" / "config.toml").write_text(
            '[target.x86_64-unknown-linux-gnu]\n'
            'rustflags = ["-C", "target-cpu=x86-64-v2", "-C", "codegen-units=1"]\n'
        )
        script = (
            "set -eo pipefail; "
            "source <(sed -n '/^level_rustflags()/,/^}/p' "
            f"{shlex.quote(str(run_sh))}); "
            f'level_rustflags v3 {shlex.quote(str(repo))}'
        )
        proc = subprocess.run(
            ["bash", "-c", script],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if proc.returncode != 0:
            # tomllib missing on this interpreter is a skip, not a failure.
            if "tomllib" in proc.stderr:
                skip_("tomllib unavailable for level_rustflags test")
                return
            fail_(f"level_rustflags failed: {proc.stderr.strip()[-400:]}")
            return
        flags = proc.stdout.split()
        if "-C" not in flags:
            fail_(f"level_rustflags dropped codegen-units pair: {proc.stdout!r}")
            return
        if "codegen-units=1" not in flags:
            fail_(f"level_rustflags lost codegen-units=1: {proc.stdout!r}")
            return
        if "target-cpu=x86-64-v2" in flags:
            fail_(f"level_rustflags kept stale target-cpu pin: {proc.stdout!r}")
            return
        if "target-cpu=x86-64-v3" not in flags:
            fail_(f"level_rustflags missing level override: {proc.stdout!r}")
            return
        pass_("level_rustflags replaces the target-cpu pin and keeps other -C flags")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


def main() -> int:
    test_harness_detects_isa_effect()
    test_host_levels_parser_matches_ldso()
    test_run_sh_guardrails()
    test_report_renderer()
    test_report_bottom_line_only_counts_gains()
    test_report_tolerates_missing_level()
    test_level_rustflags_strips_target_cpu_pair()
    print(f"\n{PASSES} passed; {FAILS} failed; {SKIPS} skipped")
    return 0 if FAILS == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
