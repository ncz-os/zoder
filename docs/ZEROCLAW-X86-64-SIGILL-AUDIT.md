# zeroclaw x86_64 SIGILL audit (2026-11-30)

Companion to [`adr/ADR-x86-64-v2-ring-c-asm.md`](adr/ADR-x86-64-v2-ring-c-asm.md).
The fleet `zoder` binary SIGILL'd (exit 132) on Sandy/Ivy Bridge CPUs because
ring 0.17.14's AES-GCM C/assembly, built by the `cc` crate from the host
compiler, carried `movbe` that the repo's `-C target-cpu=x86-64-v2` rustflag
never reached. This file records the same audit for **zeroclaw**, cloned read-
only into the zoder job workspace and inspected (not modified — it is a
separate repository and this job's delivery is zoder-only).

## What was inspected

- Source: `ssh://jasonperlow@192.168.207.101/mnt/datapool/git/zeroclaw.git`
  (ARGONAS mirror), `HEAD = 8238ce6313495f240e17be9f409671686cf14f81`
  ("Merge hv/bk-nf-zc-03-20261112").
- Dependency chain (`Cargo.lock`): `rustls 0.23.46` → **`ring 0.17.14`**
  (identical to zoder) and **`cc 1.2.62`**. `aws-lc-rs 1.18.1` is also present
  but the TLS client pins **ring**: `apps/zerocode/src/client.rs`,
  `client_crypto.rs`, `enroll.rs` all call
  `rustls::crypto::ring::default_provider()`.

## Findings

1. **Same vulnerable dependency.** zeroclaw builds ring 0.17.14 through the
   same `cc` crate, so its AES-GCM assembly has the same `movbe` exposure.

2. **No x86_64 baseline pin at all.** `zeroclaw/.cargo/config.toml` sets
   `rustflags` only for `x86_64-unknown-linux-musl` (static link-arg) and the
   Windows/ARM targets. There is **no** `-C target-cpu` for
   `x86_64-unknown-linux-gnu`, and **no** `CFLAGS_x86_64_unknown_linux_gnu`.
   A grep for `x86-64-v2` / `CFLAGS_x86_64` across the tree returns nothing.

   ```text
   .github/actions/build-release-payloads/action.yml
     60:  export CFLAGS_arm_unknown_linux_gnueabihf="-march=armv6 ..."   # ARMv6 only
   ```
   The x86_64-gnu release payload therefore compiles both halves (Rust *and*
   ring's C/asm) with the GitHub runner's default `-march` (v3+ on current
   runners). That is strictly worse than zoder's pre-fix state: zoder at least
   pinned rustc codegen to v2.

3. **The crash path is live.** `zerocode enroll` and every TLS client call go
   through `ring::default_provider()`, so a zeroclaw/zerocode binary built on a
   v3 runner SIGILLs on Sandy/Ivy Bridge the moment it opens HTTPS — the same
   "works for `--version`, dies on TLS" signature the fleet saw in zoder.

## Recommended fix (for the zeroclaw repo, not applied here)

Apply the identical two-part fix:

1. In `zeroclaw/.cargo/config.toml`:

   ```toml
   [target.x86_64-unknown-linux-gnu]
   rustflags = ["-C", "target-cpu=x86-64-v2"]

   [env]
   CFLAGS_x86_64_unknown_linux_gnu = "-march=x86-64-v2"
   ```

2. Export `CFLAGS_x86_64_unknown_linux_gnu=-march=x86-64-v2` (and, for
   defence in depth, `RUSTFLAGS=-C target-cpu=x86-64-v2`) in
   `build-release-payloads/action.yml` for `x86_64-unknown-linux-gnu`, and run
   `scripts/ci/qemu-legacy-cpu-tls.sh` (this repo's gate, portable as-is)
   against the built `zeroclaw`/`zerocode` binaries under
   `qemu-x86_64 -cpu SandyBridge`.

## Verification performed here

The mechanism was reproduced independently of either repo's build: a
`__builtin_bswap64` swap loop compiled `-O2 -march=x86-64-v3 -mtune=intel`
emits `movbe` and SIGILLs (exit 132) under `qemu-x86_64 -cpu SandyBridge`;
the same loop at `-march=x86-64-v2` has no `movbe` and runs cleanly. See the
table in the ADR. Because zeroclaw ships the same ring/cc chain with no
baseline pin, its artifact is subject to exactly this failure.

## Status

**Reported.** zeroclaw was cloned into the job workspace
(`.zeroclaw-src/`, gitignored) and audited; no changes were made to it. The
fix above should be filed as a separate zeroclaw job.
