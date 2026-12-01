# CPU-level (target-cpu) builds: methodology

zoder ships with a deliberate x86-64 **v2** pin (`.cargo/config.toml`,
POOL-ZD-001 — see `scripts/tests/cpu-baseline-tests.py`). The question this
directory answers is whether building one level higher (v3 / AVX2, or v4 /
AVX-512) is *worth any packaging change at all*. Nothing here changes product
code or the pin; it measures first.

## What runs

`run.sh` builds the same sources three times — `-C target-cpu=x86-64-v2`,
`-x86-64-v3`, `-x86-64-v4` — and records build wall time and binary size for
each, then times the CPU-bound, LLM-free paths of both projects. All builds and
scratch data stay under one workdir (default `<repo>/.bench-work`, on a real
disk — the script refuses a tmpfs/ramfs via `findmnt`) and every `target/` tree
is deleted at the end unless `KEEP_TARGETS=1`. There is no network access and no
LLM call anywhere in the measurement.

| Workload | What it exercises |
| --- | --- |
| `zoder:scan` | repo walk + read + byte classification (lines/words/bytes) of a 2.2k-file, 92 MB checkout |
| `zoder:diff` | unified-diff parsing: per-file +/- counts, hunk headers, added/removed bytes |
| `zoder:pack` | context-optimizer shape: token estimate, 64 KiB tool-output cap, stale-turn elision, digest folding |
| `zoder:json` | transcript (de)serialization: JSON writer over wide records + a byte-scan parse |
| `zoder:hash` | hashing/checksums over every file in the tree |
| `zoder:regex` | regex-free grep: literal `contains` per line (the memchr path a regex prefilter takes) |
| `zoder:config-validate` | the real `zoder` binary loading + validating its config/corpus (100 invocations/run) |
| `zeroclaw:startup` | the real `zeroclaw` binary's arg-parse + dispatch path (50 invocations/run) |
| `zeroclaw:providers-list` | provider/integration registry render from config (10 invocations/run) |
| `zeroclaw:doctor` | host diagnostics: config, env, tool probes, workspace (one invocation/run) |

The first six run through `bench/cpu-levels/harness/zeroscan`, a small,
dependency-free Rust program so the harness itself is built for the same level as
the thing it measures and the workload is a pure function of the input. In
`--digest` mode it prints a hash of every workload's result; `run.sh` diffs
those across levels, so a faster number can only be believed when the output is
byte-identical.

## How it is timed and reported

`hyperfine` when present (`--warmup 2 --runs N`), otherwise a timed loop of the
same `N` runs. Each workload's per-run marker is the median wall time across
runs; `report.py` renders median, sample stddev, and % vs the v2 baseline, plus
the conclusion: which levels beat v2 by >5% on any workload, and the build/size
cost of getting there.

The host's CPU decides what may run: `run.sh` reads the supported levels from
`ld.so --help` (falling back to `/proc/cpuinfo` flags), intersects them with the
requested set, and never runs a binary the CPU cannot execute.

## Regression test

`scripts/tests/cpu-levels-harness-tests.py` pins the property that makes the
report trustworthy: the harness must *see* an ISA effect. It builds `zeroscan`
for v2 and v3 and asserts that the auto-vectorizable probe (`probe_hash`,
SSE2 → AVX2) is materially faster at v3 relative to a probe whose codegen is
level-insensitive (`probe_ctz`) — a ratio test, so ordinary machine noise cancels
out. It also checks that the driver keeps its guardrails (tmpfs refusal,
supported-level check, level override *appended* to repo rustflags rather than
replacing them, target cleanup) and that the report renderer emits the required
table and >5% conclusion. Without the harness it fails outright (no
`bench/cpu-levels/harness`), which is the point: "no difference measured" and
"cannot measure a difference" must not look the same.

## Notes on the zeroclaw comparison

zeroclaw sets no `target-cpu`, so rustc's default (x86-64 v1) is what it ships
today. Its release profile is size-oriented (`opt-level = "z"`, `lto = "fat"`,
`codegen-units = 1`, `panic = "abort"`), which makes its default-feature build a
single long fat-LTO compile; on this operator host that compile did not finish
within a 25-minute cap. The timing-comparable target is therefore the lean
`agent-runtime` binary (`--no-default-features --features agent-runtime`), which
is the agent itself without the gateway/channel/prometheus/schema-export
bundles. This is sufficient for the question "do the CPU paths benefit from a
higher level?" — it is not a claim about the full default build's size cost,
which is reported separately when it completes.
