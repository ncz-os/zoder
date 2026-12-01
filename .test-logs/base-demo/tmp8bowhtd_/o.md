# CPU-level (target-cpu) build benchmark — h · x

Measurement of whether shipping a higher x86-64 microarchitecture level is worth it, before changing packaging. zoder currently pins `target-cpu=x86-64-v2` in `.cargo/config.toml`; zeroclaw sets no target (x86-64 v1 baseline).

- **Levels measured:** x86-64-v2, x86-64-v3, x86-64-v4 (sequential; never a level the CPU lacks)
- **Timing:** timed loop (hyperfine absent), 10 runs after warmup; median and sample stddev reported
- **No network, no LLM calls.** Every workload is deterministic; the harness prints a digest and the digests are compared across levels below.

## Build time and binary size

| Project | Level | Build (s) | Build Δ vs v2 | Binaries (bytes) | Size Δ vs v2 |
| --- | --- | ---: | ---: | ---: | ---: |
| zoder | v2 | 60.0 | +0.0% | 1,000 | +0.0% |

## Per-workload timing (median ms, stddev ms, % vs v2)

`zoder:*` workloads are the deliverable: the harness (scan / diff / pack / json / hash / regex over a 2.2k-file, 92 MB checkout) plus the real `zoder` binary's config load+validate. `zeroclaw:*` rows are context for the sibling project that ships at x86-64 v1 today.

| Workload | v2 median | v2 σ | v2 % vs v2 | v3 median | v3 σ | v3 % vs v2 | v4 median | v4 σ | v4 % vs v2 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| zoder:scan | 100.00 | 1.00 | +0.0% | 120.00 | 1.00 | +20.0% | 125.00 | 1.00 | +25.0% |

## Digest check (each level must produce identical results)

```
== v2
files=1 diff_bytes=2
```

## Conclusion

### x86-64-v3 vs x86-64-v2

Median workload change: **+20.0%** (negative = faster).
- Nothing faster by ≥5%.
- Slower by ≥5%: `zoder:scan` +20.0%

### x86-64-v4 vs x86-64-v2

Median workload change: **+25.0%** (negative = faster).
- Nothing faster by ≥5%.
- Slower by ≥5%: `zoder:scan` +25.0%

**Bottom line:** at least one zoder workload moves by >5% at a higher level — see the per-level lists above.
