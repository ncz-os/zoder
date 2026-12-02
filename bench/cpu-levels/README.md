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
   is wall-clock with a cold target dir; size is the release artifact.
2. **Run only what this CPU supports.** Levels come from glibc's own answer,
   the "supported" lines of `ld.so --help` (x86-64 defined them in the first
   place). v4 is only run when the CPU advertises it; a host without avx512f
   sees v4 skipped, not SIGILL. A host with no glibc loader — the probe is
   `/lib64/ld-linux-x86-64.so.2`, or `ld.so` on `PATH` — reports no supported
   levels and benchmarks nothing rather than guessing at an ISA level.
3. **Time.** A timed loop, ten runs per workload per level by default; every
   sample is kept, so median and stddev come from the raw values. A run whose
   command fails is reported and its sample dropped; a workload that fails
   every rep becomes a `failed` row in the report and fails the harness,
   instead of quietly disappearing from the table.
4. **Report.** Writes the table to `bench/cpu-levels/<hostname>-<date>.md`
   (the run above produced `proteus-20261130.md`).

Build dirs live in `.cpu-levels-work/` inside the repo checkout and are deleted
after each build and at the end. The workspace itself is findmnt-checked
against tmpfs before anything is measured: wall-clock and binary size on
RAM-backed storage are numbers nobody should trust.

## Workloads

| workload | times |
|---|---|
| `zoder_config_validate` | the released `zoder config --validate`: startup + config parse |
| `context_digest` | `context_opt::digest_turns`: line scan, diff-path/decision/todo extraction |
| `context_elide` | `context_opt::elide_stale`: byte checks + stub rendering over every turn |
| `content_hash` | FNV-1a over the raw transcript bytes |

The last three run through `micro_bench.rs`, a standard-library-only port of
zoder's `context_opt` passes compiled with `rustc -C target-cpu=<level>`. That
matters: piping through `python3` or system `grep` would time the *same* binary
at every level and only measure noise. Here the level changes the machine code
being timed, which is the whole point.

The micro-benchmark's JSON reader is deliberately strict: a malformed
`\uXXXX` escape, a lone surrogate, a bad number or trailing data is a parse
error (exit 2), never a silently substituted replacement character. A fixture
it cannot decode is a bug in the fixture, and a benchmark that "measures" a
mis-parsed input is worse than one that stops. The shipped binaries, which
read the same transcripts today, are the reason this is pinned by tests.

`micro_bench.rs` also implements `tokens` (`estimate_tokens` over every turn),
which the offline test suite uses to read back what the decoder produced; it is
not part of the harness's timing table because byte/4 accounting is a division,
not a workload.

When the host does not advertise the level under test, the micro-benchmark is
built for the host's floor (`micro_bench_level`, e.g. v2 on a v2/v3 host) so
it can actually run; the report states which codegen each row used.

Input is a transcript-shaped JSON built from the zeroclaw checkout (every
`.rs`/`.toml`/`.md` file as one turn), so the tree scan and context packing run
over realistic source code.

## Use

```sh
bench/cpu-levels/run.sh                       # full run, writes the report
LEVELS="x86-64-v2 x86-64-v3" bench/cpu-levels/run.sh
RUNS=10 bench/cpu-levels/run.sh
SKIP_BUILD=1 bench/cpu-levels/run.sh          # reuse a previous build tree
SKIP_ZEROCLAW=1 bench/cpu-levels/run.sh       # zoder only, no second checkout
ZEROCLAW_DIR=/path/to/zeroclaw bench/cpu-levels/run.sh
```

Raw per-run samples and logs land in `.cpu-levels-out/` (gitignored). Reviewing
the harness:

```sh
python3 scripts/tests/cpu-levels-tests.py     # offline; no builds, no network
```

## Reading the result

`vs v2` is the change in the measured time: **positive means the higher level
finished faster**. The build table uses the same word for the same signed
quantity, so a negative entry there means the *build* was slower, which is what
the column header says.

The conclusion states, per workload, the v3 and v4 gain over v2 and whether
any exceeds **5%** — the threshold at which a narrower hardware floor is worth
considering. A result below 5% means the artifact should keep targeting v2.
