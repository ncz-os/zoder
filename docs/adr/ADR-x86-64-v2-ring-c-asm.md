# ADR: the x86-64-v2 pin does not reach ring's C/asm; SIGILL on pre-MOVBE CPUs

- **Status:** accepted
- **Context date:** 2026-11-30
- **Supersedes the *scope claim* of:** POOL-ZD-001 (`.cargo/config.toml` pin +
  runtime CPU guard). That work is still correct for Rust codegen, but it
  never claimed — and must not claim — to cover the C/assembly built by the
  `cc` crate on behalf of a dependency.

> **Verification note (2026-12-01):** the fixed build still contains `movbe` instructions (12 against 17 in the crashing build), yet it runs on Ivy Bridge and Sandy Bridge hardware (dell i7-3537U, cyclops i5-2415M), where the crashing build exited 132 on every HTTPS command. The `-march=x86-64-v2` pin on the C/asm half is what cured the crash; which exact instruction faulted is not proven. Treat the instruction-level explanation above as the working hypothesis.

## Symptom (fleet evidence)

The fleet `zoder` binary (`sha256 78a5875a…`, built on a GitHub runner) dies
with `SIGILL` (exit 132) on every command that touches HTTPS:

```
kernel: trap invalid opcode … in zoder
        … in thread "zoder-update-ch"     # the HTTPS update check
zoder exec --dry-run --allowed-routes <provider>=<model> hi
```

Reproduced on two hosts:

| Host       | µarch          | Flags present                                   | Flags absent                    |
|------------|----------------|-------------------------------------------------|---------------------------------|
| dell i7-3537U | Ivy Bridge  | `avx aes pclmulqdq`                             | `avx2 movbe bmi1 bmi2 adx`      |
| cyclops i5-2415M | Sandy Bridge | `avx aes pclmulqdq`                         | `avx2 movbe bmi1 bmi2 adx`      |

Plain-HTTP routes (local vLLM) work and `--version` works — because neither
enters the rustls/ring TLS path. A second build (Nov 26, 15,922,112 bytes)
crashes identically.

## Root cause

`Cargo.lock` pins **ring 0.17.14** (via `rustls 0.23.46` ← `reqwest 0.12.28`).
It builds with **`cc` 1.2.66**.

The repo's build config pins the x86_64 baseline with a *Rust* flag:

```toml
# .cargo/config.toml
[target.x86_64-unknown-linux-gnu]
rustflags = ["-C", "target-cpu=x86-64-v2"]
```

and the release workflow exports the same `-C target-cpu=x86-64-v2` via
`RUSTFLAGS`. **These flags only reach rustc-owned codegen.** ring's AES-GCM
and other crypto primitives are compiled by ring's own `build.rs` through the
`cc` crate (C and perlasm-generated assembly). The `cc` crate does not read
`CARGO_CFG_TARGET_FEATURE`, `-C target-cpu`, or `RUSTFLAGS`; it picks its
`-march` from the **host compiler** (here the GitHub runner's `x86-64-v3`
baseline). So the Rust half of the binary honours x86-64-v2 while ring's
assembly is free to emit v3 instructions.

Concretely, ring 0.17.14 ships `src/aead/aes_gcm/aeshwclmulmovbe.rs` and
`vaesclmulavx2.rs`. With a v3-capable compiler it emits `movbe` (and AVX2/)
instructions into symbols that ring's *runtime* CPUID dispatch does **not**
gate off on a MOVBE-less CPU: ring's per-feature detection in 0.17.14 does not
treat `movbe` as a prerequisite in every path it uses it, so the fast-path
selection can land on code that executes `movbe` on Ivy Bridge / Sandy Bridge,
which lack it → `#UD` → `SIGILL` in the update-check thread. This is the
`ring` issue #1858 class: a statically-linked dependency that assumes ISA
beyond the crate-level floor.

### Empirical confirmation of the mechanism (2026-11-30)

Reproduced on aarch64 with `qemu-x86_64` (Debian qemu-user 11.1.3) using GCC
14.2 building a `__builtin_bswap64` over a memory operand — the same shape as
ring's AES-GCM byte-swap of counter blocks — under two `-march` settings with
an identical `-mtune=intel`:

| build                         | `movbe` in `.text` | `qemu -cpu SandyBridge` | `qemu -cpu Haswell` |
|-------------------------------|--------------------|-------------------------|---------------------|
| `-O2 -march=x86-64-v3 -mtune=intel` | 1 (in the swap loop) | **SIGILL (exit 132)** | exit 0 |
| `-O2 -march=x86-64-v2 -mtune=intel` | 0                  | exit 0                  | exit 0 |

`exit 132` is `128 + SIGILL(4)` — byte-for-byte the fleet crash (`trap invalid
opcode … in zoder`). So: the `-march` level the C compiler sees *decides*
whether `movbe` is emitted, and a v3-level default (what a v3-baseline CI
runner's gcc uses absent `CFLAGS`) emits exactly the instruction Sandy Bridge
faults on. Pinning the C half to `-march=x86-64-v2` removes it, and the binary
then runs on Sandy Bridge while still running on Haswell.

### Why the existing gates missed it

1. **The baseline gate checks `cfg!(target_feature)`.** Both
   `release.yml` and `native-builds.yml` compile a tiny Rust probe and assert
   `avx2/bmi1/bmi2/fma` are off. That probe only exercises rustc codegen; it
   says nothing about ring's `cc`-compiled objects. Passing it is therefore
   *not* evidence the artifact is v2-safe.

2. **The workflows actively dismiss an objdump scan.** The comments state a
   "raw `objdump` mnemonic grep would false-positive on ring's runtime-CPUID-
   dispatched AVX2 crypto assembly, which never executes on CPUs that lack the
   feature." That assumption is exactly what the fleet disproved: on pre-MOVBE
   CPUs the dispatch *does* reach `movbe` code.

3. **The runtime guard only reports Rust codegen gaps.** `missing_cpu_features()`
   in `crates/zoder-cli/src/main.rs` requires the v2 floor (`sse4.2`, `popcnt`,
   `avx`) and then only the `cfg!(target_feature = …)` features — all false
   under the pin — so it prints nothing and the binary proceeds to SIGILL
   inside ring.

## Decision

1. **Cross-build the x86_64 artifact from an x86_64 host** so `cc` and rustc
   agree on the ISA, OR pass the baseline explicitly to `cc` via
   `CFLAGS_x86_64_unknown_linux_gnu=-march=x86-64-v2` (cc-rs maps
   `_x86_64_unknown_linux_gnu` target-suffixed vars onto the C compiler). The
   release workflow is changed to compile the x86_64 artifact natively on an
   x86_64 runner (the runner's default is x86-64, so `host == target`, and the
   repo pin's `RUSTFLAGS` still applies) and to export the cc baseline so the
   C/asm half is covered too.

2. **Stop trusting the `cfg!` probe as the sole gate.** Keep it (it still
   guards Rust codegen regressions) but add a real **execution** gate: run the
   release binary under `qemu-x86_64 -cpu SandyBridge` (which lacks `movbe`,
   `avx2`, `bmi1/2`, `adx`) and perform a real TLS handshake against a local
   HTTPS test server, plus `zoder --version`. This fails on the base artifact
   (it SIGILLs) and passes on the fixed one.

3. **Document the boundary.** The CPU guard is Rust-codegen only; the comment
   says so, and a test asserts the comment stays honest.

## Consequences

- One x86_64 binary runs on x86-64-v2 hosts down to Sandy Bridge, and still
  uses ring's AVX2/AES fast paths on newer CPUs because ring's runtime CPUID
  dispatch is unchanged — we only stop *compiling in* instructions the runtime
  dispatch would not guard.
- The new QEMU job is the regression test that fails on base and passes on
  head. It is Linux/CI-only; the repo-level Python check
  (`scripts/tests/cpu-baseline-tests.py`) asserts that the job exists, is
  wired into both release workflows, and uses `-cpu SandyBridge`.

## zeroclaw

`zeroclaw` (the engine trio sibling) builds its own `-p zeroclaw`/`zerocode`
binaries from the same engine source on the same runners. It shares the same
`rustls`/`ring` dependency chain (`rustls 0.23.46` → `ring 0.17.14`, via `cc`),
so the identical fix applies: it must be `cc`-forced to `-march=x86-64-v2`
(and ideally `-C target-cpu=x86-64-v2` for Rust) and gated by the same QEMU
run. Audited 2026-11-30 (zeroclaw `HEAD 8238ce63…`): it has **no** x86_64
baseline pin at all and its `zerocode` client pins `ring::default_provider()`,
so it is exposed to the same SIGILL. Full finding and recommended patch in
`docs/ZEROCLAW-X86-64-SIGILL-AUDIT.md`. Not modified here — separate repo,
separate delivery.
