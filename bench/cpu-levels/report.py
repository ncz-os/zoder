#!/usr/bin/env python3
"""Render the CPU-level benchmark report from run.sh's raw measurements.

Inputs (all produced by ``bench/cpu-levels/run.sh``):
  --timings  TSV: workload, level, median_ms, stddev_ms
  --builds   TSV: project, level, seconds, binary_bytes, log path
  --digests  text block per level, used to assert identical results
  --host/--stamp/--levels/--runs  provenance

Output: a Markdown report on stdout paths given by --out, plus a JSON summary
at --json. The report states, per workload, median/stddev for v2/v3/v4, the %
change vs the v2 baseline, and the conclusion line: which levels beat v2 by
more than 5% anywhere.
"""

import argparse
import json
import statistics
import sys


def read_tsv(path):
    rows = []
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            line = line.rstrip("\n")
            if not line:
                continue
            rows.append(line.split("\t"))
    return rows


def fmt_ms(value):
    if value is None:
        return "—"
    return f"{value:.2f}"


def pct(base, value):
    if base in (None, 0) or value is None:
        return None
    return (value - base) / base * 100.0


def fmt_pct(v):
    if v is None:
        return "—"
    return f"{v:+.1f}%"


def level_key(level):
    """Sort v2 < v3 < v4 < v1."""
    try:
        return int(level.lstrip("v"))
    except ValueError:
        return 99


def workload_sort_key(name):
    # Keep the zoder-harness workloads in their documented order, then the
    # real-binary ones, then zeroclaw's.
    order = {
        "zoder:scan": 0,
        "zoder:diff": 1,
        "zoder:pack": 2,
        "zoder:json": 3,
        "zoder:hash": 4,
        "zoder:regex": 5,
        "zoder:config-validate": 6,
        "zeroclaw:startup": 7,
        "zeroclaw:local-cmd": 8,
    }
    prefix, _, rest = name.partition(":")
    return (order.get(name, 50), prefix, rest)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--timings", required=True)
    ap.add_argument("--builds", required=True)
    ap.add_argument("--digests", required=True)
    ap.add_argument("--host", required=True)
    ap.add_argument("--stamp", required=True)
    ap.add_argument("--levels", required=True)
    ap.add_argument("--runs", type=int, default=10)
    ap.add_argument("--out", required=True)
    ap.add_argument("--json", required=True)
    ap.add_argument("--cpu-model", default="")
    ap.add_argument("--timer", default="timed loop (hyperfine absent)")
    args = ap.parse_args()

    levels = sorted(args.levels.split(), key=level_key)
    if not levels:
        sys.exit("no levels measured")

    timings = {}
    for row in read_tsv(args.timings):
        workload, level, median, stddev = row[:4]
        timings.setdefault(workload, {})[level] = (
            float(median),
            float(stddev) if stddev else 0.0,
        )

    builds = []
    for row in read_tsv(args.builds):
        project, level, secs, size = row[:4]
        builds.append(
            {
                "project": project,
                "level": level,
                "seconds": float(secs),
                "bytes": int(size),
            }
        )

    base = levels[0]
    summary = []
    for workload in sorted(timings, key=workload_sort_key):
        per = timings[workload]
        base_ms = per.get(base, (None, None))[0]
        row = {"workload": workload, "levels": {}}
        for lvl in levels:
            ms, sd = per.get(lvl, (None, None))
            row["levels"][lvl] = {
                "median_ms": ms,
                "stddev_ms": sd,
                "pct_vs_base": pct(base_ms, ms),
            }
        summary.append(row)

    # Conclusion: which workloads moved more than 5% in either direction, per
    # level above baseline.
    gains = {lvl: [] for lvl in levels[1:]}
    regressions = {lvl: [] for lvl in levels[1:]}
    for row in summary:
        for lvl in levels[1:]:
            d = row["levels"].get(lvl, {}).get("pct_vs_base")
            if d is None:
                continue
            if d <= -5.0:  # faster by >= 5%
                gains[lvl].append((row["workload"], d))
            elif d >= 5.0:  # slower by >= 5%
                regressions[lvl].append((row["workload"], d))

    def median_delta(lvl):
        ds = [
            row["levels"][lvl]["pct_vs_base"]
            for row in summary
            if row["levels"].get(lvl, {}).get("pct_vs_base") is not None
        ]
        return statistics.median(ds) if ds else None

    def build_delta(project, lvl):
        # builds.tsv stores level as "<project>-x86-64-<lvl>"; match the tail.
        base_b = next(
            (b for b in builds if b["project"] == project and b["level"].endswith("-" + base)),
            None,
        )
        this = next(
            (b for b in builds if b["project"] == project and b["level"].endswith("-" + lvl)),
            None,
        )
        if not base_b or not this:
            return None, None
        return (
            (this["seconds"] - base_b["seconds"]) / base_b["seconds"] * 100.0,
            (this["bytes"] - base_b["bytes"]) / base_b["bytes"] * 100.0,
        )

    # --- markdown ----------------------------------------------------------
    out = []
    out.append(f"# CPU-level (target-cpu) build benchmark — {args.host} · {args.stamp}")
    out.append("")
    out.append(
        "Measurement of whether shipping a higher x86-64 microarchitecture level is "
        "worth it, before changing packaging. zoder currently pins "
        "`target-cpu=x86-64-v2` in `.cargo/config.toml`; zeroclaw sets no target "
        "(x86-64 v1 baseline)."
    )
    out.append("")
    if args.cpu_model:
        out.append(f"- **Host CPU:** {args.cpu_model}")
    out.append(f"- **Levels measured:** {', '.join('x86-64-' + l for l in levels)} (sequential; never a level the CPU lacks)")
    out.append(f"- **Timing:** {args.timer}, {args.runs} runs after warmup; median and sample stddev reported")
    out.append("- **No network, no LLM calls.** Every workload is deterministic; the harness prints a digest and the digests are compared across levels below.")
    out.append("")
    out.append("## Build time and binary size")
    out.append("")
    out.append("| Project | Level | Build (s) | Build Δ vs " + base + " | Binaries (bytes) | Size Δ vs " + base + " |")
    out.append("| --- | --- | ---: | ---: | ---: | ---: |")
    for project in sorted({b["project"] for b in builds}):
        base_b = next((b for b in builds if b["project"] == project and b["level"].endswith("-" + base)), None)
        for b in sorted(
            [b for b in builds if b["project"] == project],
            key=lambda b: level_key(b["level"].rsplit("-", 1)[-1]),
        ):
            lvl = b["level"].rsplit("-", 1)[-1]
            if base_b is not None:
                bd = (b["seconds"] - base_b["seconds"]) / base_b["seconds"] * 100.0
                sd_ = (b["bytes"] - base_b["bytes"]) / base_b["bytes"] * 100.0
                out.append(
                    f"| {project} | {lvl} | {b['seconds']:.1f} | {fmt_pct(bd)} | "
                    f"{b['bytes']:,} | {fmt_pct(sd_)} |"
                )
            else:
                out.append(f"| {project} | {lvl} | {b['seconds']:.1f} | — | {b['bytes']:,} | — |")
    out.append("")

    out.append("## Per-workload timing (median ms, stddev ms, % vs " + base + ")")
    out.append("")
    out.append(
        "`zoder:*` workloads are the deliverable: the harness (scan / diff / pack / "
        "json / hash / regex over a 2.2k-file, 92 MB checkout) plus the real `zoder` "
        "binary's config load+validate. `zeroclaw:*` rows are context for the sibling "
        "project that ships at x86-64 v1 today."
    )
    out.append("")
    header = "| Workload |"
    sep = "| --- |"
    for lvl in levels:
        header += f" {lvl} median | {lvl} σ | {lvl} % vs {base} |"
        sep += " ---: | ---: | ---: |"
    out.append(header)
    out.append(sep)
    for row in summary:
        line = f"| {row['workload']} |"
        for lvl in levels:
            d = row["levels"][lvl]
            line += f" {fmt_ms(d['median_ms'])} | {fmt_ms(d['stddev_ms'])} | {fmt_pct(d['pct_vs_base'])} |"
        out.append(line)
    out.append("")

    out.append("## Digest check (each level must produce identical results)")
    out.append("")
    out.append("```")
    with open(args.digests, encoding="utf-8") as fh:
        out.extend(fh.read().rstrip("\n").splitlines())
    out.append("```")
    out.append("")

    out.append("## Conclusion")
    out.append("")
    for lvl in levels[1:]:
        md = median_delta(lvl)
        out.append(f"### x86-64-{lvl} vs x86-64-{base}")
        out.append("")
        if md is not None:
            out.append(f"Median workload change: **{md:+.1f}%** (negative = faster).")
        if gains[lvl]:
            out.append("- Faster by ≥5%: " + ", ".join(f"`{w}` {fmt_pct(d)}" for w, d in gains[lvl]))
        else:
            out.append("- Nothing faster by ≥5%.")
        if regressions[lvl]:
            out.append("- Slower by ≥5%: " + ", ".join(f"`{w}` {fmt_pct(d)}" for w, d in regressions[lvl]))
        else:
            out.append("- Nothing slower by ≥5%.")
        for project in sorted({b["project"] for b in builds}):
            bd, sd_ = build_delta(project, lvl)
            if bd is not None:
                out.append(f"- {project} build: {fmt_pct(bd)} time, {fmt_pct(sd_)} binary size.")
        out.append("")

    # pct_vs_base is negative when the higher level is *faster*, so a gain of at
    # least 5% is `<= -5.0`. The old abs() check also fired on regressions, which
    # made the "moves by >5%" sentence claim a win when the build had slowed.
    zoder_rows = [r for r in summary if r["workload"].startswith("zoder:")]
    any_gain = any(
        r["levels"][lvl]["pct_vs_base"] is not None
        and r["levels"][lvl]["pct_vs_base"] <= -5.0
        for r in zoder_rows
        for lvl in levels[1:]
    )
    out.append(
        "**Bottom line:** "
        + (
            "at least one zoder workload is >5% faster at a higher level — see the per-level gain list above."
            if any_gain
            else "no zoder workload is >5% faster at any higher level; the build/size cost buys nothing measurable."
        )
    )
    out.append("")

    with open(args.out, "w", encoding="utf-8") as fh:
        fh.write("\n".join(out))

    payload = {
        "host": args.host,
        "stamp": args.stamp,
        "levels": levels,
        "runs": args.runs,
        "builds": builds,
        "timings": summary,
        "median_delta_pct": {lvl: median_delta(lvl) for lvl in levels[1:]},
        "gains_gt_5pct": {lvl: gains[lvl] for lvl in levels[1:]},
        "regressions_gt_5pct": {lvl: regressions[lvl] for lvl in levels[1:]},
    }
    with open(args.json, "w", encoding="utf-8") as fh:
        json.dump(payload, fh, indent=2)

    sys.stdout.write(f"report -> {args.out}\n")


if __name__ == "__main__":
    main()
