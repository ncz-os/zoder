# CPU-level builds: measurement harness

Answers one question before anyone touches packaging: **does building for a
higher x86-64 microarchitecture level make the shipped binaries measurably
faster on the CPU-bound work they do without a model?**

Today zoder pins `target-cpu=x86-64-v2` in `.cargo/config.toml` (the fleet's
compatibility floor, see POOL-ZD-001) and zeroclaw lets the toolchain default
to `x86-64` (v1). Raising either level shrinks the set of CPUs that can run the
artifact, so it has to buy something first.

## What it does

`run.sh` builds the release binary of both repos three times, once per level,
then times the CPU-bound paths that ship in those binaries and run locally.
No network, no model calls, no product code is changed.

1. **Build.** `RUSTFLAGS="-C target-cpu=<level>"` overrides the repo's pinned
   level for that one build. Every other flag in the repo's `.cargo/config.toml`
   or profile still applies (zeroclaw's `opt-level = "z"` + fat LTO, zoder's
   thin LTO), because RUSTFLAGS only replaces the target-cpu value. Build time
   is wall-clock with a cold target dir; size is the stripped artifact.
2. **Run only what this CPU supports.** Levels come from `ld.so --help`'s
   "supported" lines. v4 is only run when the CPU advertises avx512f; a host
   without it sees v4 skipped, not SIGILL.
3. **Time.** hyperfine when it is installed, otherwise a timed loop. Ten runs
   per workload per level by default; median and stddev are reported.
4. **Report.** Writes the table to `bench/cpu-levels/<hostname>-20261130.md`.

Build dirs live in `.cpu-levels-work/` inside the repo checkout (findmnt-checked
against tmpfs) and are deleted after each build and at the end.

## Workloads

| workload | times |
|---|---|
| `zoder_config_validate` | the released `zoder config --validate`: startup + config parse |
| `context_digest` | `context_opt::digest_turns`: line scan, diff-path/decision/todo extraction |
| `context_elide` | `context_opt::elide_stale`: byte checks + stub rendering over every turn |
| `token_accounting` | `budget::estimate_tokens` over all turns |
| `content_hash` | FNV-1a over the raw transcript bytes |

The last four run through `micro_bench.rs`, a standard-library-only port of
zoder's `context_opt` passes compiled with `rustc -C target-cpu=<level>`. That
matters: piping through `python3` or system `grep` would time the *same* binary
at every level and only measure noise. Here the level changes the machine code
being timed, which is the whole point.

Input is a transcript-shaped JSON built from the zeroclaw checkout (every
`.rs`/`.toml`/`.md` file as one turn), so the tree scan and context packing run
over realistic source code.

## Use

```sh
bench/cpu-levels/run.sh                       # full run, writes the report
LEVELS="x86-64-v2 x86-64-v3" bench/cpu-levels/run.sh
RUNS=10 bench/cpu-levels/run.sh
SKIP_BUILD=1 bench/cpu-levels/run.sh          # reuse a previous build tree
ZEROCLAW_DIR=/path/to/zeroclaw bench/cpu-levels/run.sh
```

Raw per-run samples and logs land in `.cpu-levels-out/` (gitignored). Reviewing
the harness:

```sh
python3 scripts/tests/cpu-levels-tests.py     # offline; no builds, no network
```

## Reading the result

The conclusion line states, per workload, the v3 and v4 gain over v2 and whether
any exceeds **5%** — the threshold at which a narrower hardware floor is worth
considering. A result below 5% means the artifact should keep targeting v2.
