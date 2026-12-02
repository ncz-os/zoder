# CPU-level builds: is x86-64-v3 / v4 worth it? — proteus — 20261130

Measurement only: no product code changed. The question was whether pinning a
higher `target-cpu` (zoder ships `x86-64-v2`; zeroclaw takes the toolchain
default, i.e. `x86-64` v1) buys enough speed to offset distributing v3/v4
artifacts and excluding older hosts.

## Host CPU

- **Model:** Intel(R) Core(TM) Ultra 7 265 (max 6500.0000 MHz)
- **glibc supported levels** (`ld.so --help`): x86-64-v3 (supported, searched), x86-64-v2 (supported, searched)
- **avx2:** yes, **avx512f:** no, **avx_vnni:** yes

Levels actually benchmarked: x86-64-v2, x86-64-v3. A level is only run when this CPU advertises it; v4 is never executed
without avx512f.

## Build time and binary size

| repo | level | build time | binary size | vs v2 (time) |
|---|---|---|---|---|

Build time is wall-clock with a cold target dir; binary size is the stripped
release artifact. RUSTFLAGS=`-C target-cpu=<level>` overrides the repo's
pinned level for that build only, leaving every other rustflag in place.

## Workloads (median / stddev, ms)

Each workload is Rust code compiled at the level under test (`micro_bench.rs`,
an exact port of zoder's `context_opt` passes) or the released zoder binary
itself, so the CPU level changes the machine code being timed. Pipes through
python/grep are deliberately absent: those processes are the same binary at
every level, so timing them would only measure noise.

| workload | what it times |
|---|---|
| zoder_config_validate | `zoder config --validate` startup + config parse (the shipped binary) |
| context_digest | `digest_turns`: line scan, diff-path/decision/todo extraction |
| context_elide | `elide_stale`: byte checks + stub rendering over every turn |
| content_hash | FNV-1a over the raw transcript bytes |

Micro-benchmark rows are in **µs** (per-iteration median, ns/1000); the
`zoder_config_validate` row is whole-process wall time in **ms**.
|---|---|---|---|---|---|
| zoder_config_validate | x86-64-v2 | 10 | 1.0 | 0.4 | +0.0% |
| zoder_config_validate | x86-64-v3 | 10 | 2.0 | 0.6 | -100.0% |
| context_digest | x86-64-v2 | 10 | 146978.5 | 2608.6 | +0.0% |
| context_digest | x86-64-v3 | 10 | 146991.8 | 1175.4 | -0.0% |
| context_elide | x86-64-v2 | 10 | 7121.9 | 131.8 | +0.0% |
| context_elide | x86-64-v3 | 10 | 7443.5 | 152.9 | -4.5% |
| content_hash | x86-64-v2 | 10 | 51326.4 | 1031.2 | +0.0% |
| content_hash | x86-64-v3 | 10 | 53683.1 | 757.0 | -4.6% |

Positive `vs v2` means the higher level finished faster.

## Conclusion

Does any workload clear the 5% bar?

- **zoder_config_validate**: v3 -100.0%, v4 —
- **context_digest**: v3 -0.0%, v4 —
- **context_elide**: v3 -4.5%, v4 —
- **content_hash**: v3 -4.6%, v4 —

Best v3 gain: -0.0% on `context_digest` — below the 5% bar.

No CPU-bound, LLM-free path gained 5% anywhere, so moving the baseline above
x86-64-v2 would not pay for the narrower hardware compatibility. Keep the
existing v2 pin.

## Reproduce

```sh
# from the repo root, on the host above:
bench/cpu-levels/run.sh
```

Raw per-run logs and samples: `.cpu-levels-out/` (gitignored; regenerate with the script).
