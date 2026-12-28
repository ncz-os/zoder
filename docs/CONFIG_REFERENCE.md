# zoder configuration reference

Read from the Rust sources (`crates/zoder-core/src/config.rs`,
`crates/zoder-core/src/budget.rs`, `crates/zoder-cli/src/agentic.rs`,
`crates/zoder-cli/src/main.rs`), the standalone template
(`config.standalone.toml`, via `zoder init --profile standalone`) and
the fleet template (`config.fleet.toml`, via `zoder init --profile
fleet`). Every statement cites file and function. Placeholders only;
no fleet addresses, no keys.

## Key table (checked by `scripts/test_config_reference.py`)

| key |
| --- |
| `[deployment].mode` |
| `[profile].name` |
| `[profile].default` |
| `[profile].default_provider` |
| `[profile].primary_model` |
| `[profile].reviewer_model` |
| `[[providers]].id` |
| `[[providers]].base_url` |
| `[[providers]].kind` |
| `[[providers]].auth` |
| `[[providers]].engine_provider_ref` |
| `[[providers]].model_aliases` |
| `[[providers]].paid` |
| `[[providers]].billing` |
| `[[providers]].serves` |
| `[[providers]].max_context_tokens` |
| `[model_families]` |
| `[budget].max_cost_per_call_usd` |
| `[budget].daily_cap_usd` |
| `[budget].weekly_cap_usd` |
| `[budget].monthly_cap_usd` |
| `[budget].est_output_tokens` |
| `[review].max_diff_bytes` |
| `[review].max_hunk_bytes` |
| `[review].exclude` |
| `[review].route_defaults` |
| `[review].escalate` |
| `[review].confirm` |
| `[context].enabled` |
| `[routing].scenario` |
| `[providers.models.custom.*]` |
| `[agents.*].model` |
| `[agents.*].reviewer_model` |
| `[agents.*].model_provider` |
| `[agents.*].risk_profile` |
| `[agents.*].runtime_profile` |

## Routing overlay

- `[deployment].mode` is `standalone` (default) or `fleet`
  (`config.rs:DeploymentConfig::mode`, `DeploymentMode`). Profile-
  dependent defaults resolve through one accessor
  (`config.rs:ProfileDefaults`): standalone keeps fleet tuning out
  unless opted in.
- `[profile]` carries `name`, `default`, `default_provider`,
  `primary_model` (author model) and `reviewer_model`
  (`config.standalone.toml`, `[profile]` block). `reviewer_model` is an
  ordered chain, head first, comma-separated
  (`config.rs:parse_reviewer_chain`); with one key the unavailable
  entry fails and zoder warns before falling back
  (`config.standalone.toml` reviewer comment).
- `[[providers]]` entries become routable `Provider`s
  (`config.rs:Provider`, `VendorOverlay::providers` merge at
  `config.rs:4994`). Fields:
  - `id`, `base_url` (the standalone template uses the host-free
    `unset` sentinel and refuses to send while it stands;
    `config.standalone.toml` providers comment),
  - `kind`: `openai-chat` | `openai-responses` | `azure-openai` |
    `anthropic` | `custom` (`config.rs:Provider::kind`),
  - `auth`: `none` | `env { var }` | `Bearer { token }` (discouraged,
    ad-hoc) | `ApiKeyHeader { header, var }` for gateways with a custom
    header (`config.rs:Auth`). Debug output never prints a live secret
    (`config.rs:impl Debug for Auth`).
  - `engine_provider_ref`: the exact zeroclaw provider reference such
    as `custom.minimax` (`config.rs:EngineProviderRoute`,
    `config.rs:Provider::engine_provider_ref`); compatibility is
    checked by `engine_kind_is_compatible` /
    `engine_endpoint_is_compatible` (`config.rs`).
  - `model_aliases`, `paid`, `billing` (`BillingMode`: metered and
    flat-plan variants; `config.rs:Provider`, `is_flat_plan`),
    `serves` (model-id prefix list), `max_context_tokens` (conservative
    working window even when the provider advertises more;
    `config.standalone.toml`),
  - `azure_api_version`, `overload_backoff_min_s`,
    `first_token_timeout_s`, `stream`, `rate_limit_group`
    (default: the provider's own `id`), `max_concurrent`,
    `max_requests_per_minute` (`config.rs:Provider`).
  - optional `subscription` with quota `windows` (`name`, `hours`,
    `unit`, `cap`, `models`, `observability`, `reset`;
    `config.rs:QuotaWindow`, `SubscriptionPlan`).
- `[model_families]` maps a served model id or glob to a family name
  (`config.rs:Config::model_families`). Matching is case-insensitive;
  empty keys, wildcard-only keys, empty families and case-colliding
  keys are load-time errors (`config.rs` model-family validation).
- `[budget]` fields: `max_cost_per_call_usd` (per-call estimate
  ceiling; gated by confirmation or `--allow-paid`),
  `daily_cap_usd` (UTC-day spend cap), `weekly_cap_usd` (UTC ISO-week
  spend cap), `monthly_cap_usd` (rolling month-to-date cap against the
  local ledger), `est_output_tokens` (default 1024)
  (`budget.rs:Budget`). Caps gate paid calls only; `0` or absent
  disables a cap (`config.standalone.toml` budget comment).
- A trip of `daily_cap_usd`, `weekly_cap_usd` or `monthly_cap_usd` is a
  HOST-wide event: it writes the cooldown marker
  `<ledger path>.cooldown.json` beside the ledger (expiring at the end of
  the tripped window — UTC midnight, Monday 00:00 UTC, or month start),
  and every worker on the host then skips metered routes until it expires
  or a call fits again. No key configures it — the marker is derived
  from the cap and the ledger path. Format and reader contract:
  [`HOST_COOLDOWN.md`](HOST_COOLDOWN.md)
  (`budget.rs:Budget::evaluate_call_windows_with_host_cooldown`,
  `host_cooldown.rs`).
- `[review]`: `max_diff_bytes` (CLI `--max-diff-bytes`),
  `max_hunk_bytes` (CLI `--max-hunk-bytes`), `exclude` globs (plus
  `.zoderignore` and `--exclude`), per-route `route_defaults` keyed by
  reviewer model id, optional `escalate` (high-risk paths needing a
  non-local reviewer), `[review.confirm]` (confirm-on-reject chain and
  per-severity limits; `insufficient`/`confirmer_failed` never demote)
  (`config.rs:ReviewConfig`, `ReviewConfirmConfig`,
  `RouteReviewDefaults`).
- `[context]`: standalone leaves levers off (`enabled = false` with
  conservative per-provider windows);
  fleet selects `profile = "fleet"`
  (`config.standalone.toml`, `config.fleet.toml`).
- `[routing].scenario` picks one of four built-in presets (default
  `balanced`); `[routing.scenarios.<name>]` overrides
  (`config.rs:Config::routing`, `RoutingConfig`).

## Engine config surface

- `[providers.models.<family>.<alias>]`: provider profile with `model`,
  `uri`, `api_key`, `native_tools`, per-profile `request_timeout_s`
  (`config.rs:EngineProviderRoute::from_toml`, `from_json`;
  `[providers.models.custom.groq]` shape exercised in
  `config.rs` engine-registry tests).
- `[agents.<alias>]`: `model` (author pin; beats `primary_model`,
  loses to `-m`), `reviewer_model` (beats `reviewer_model`, loses to
  `--reviewer`), `model_provider` (zeroclaw provider chain when `model`
  is unset), `risk_profile` (for example `default`),
  `runtime_profile` (for example `zoder_coder`)
  (`config.rs:AliasedAgentConfig`, engine-registry test shape).

## Environment variables

- `ZODER_HOME`: config directory (`$ZODER_HOME/config.json`,
  `$ZODER_HOME/config.<vendor>.toml` overlays); empty, relative or
  unresolvable values are rejected
  (`config.rs:resolve_home_from`, `Config::load`).
- `ZEROCLAW_CONFIG_DIR`: process-global engine config source; engine
  overrides layer on top of it. Must not be mutated by the runner
  (`agentic.rs` engine-config docs).
- `ZEROCLAW_SOCKET`: daemon socket; the runner points it at the job
  home's `daemon.sock` (`agentic.rs`, socket setup).
- `MNEMOS_URL` / `MNEMOS_TOKEN`: loop-event memory backend (read by
  the loop-events path; unset disables it).
- `HIVE_JOB_ID`: present when running under Hive; drives the
  `ZODER_LOOP_RESULT` line (`agentic.rs` loop-result docs).
- `ZODER_LOOP_RESULT`: `1` forces the result line, `0` suppresses it
  even under Hive (`agentic.rs`).
- `ZODER_TIMEOUT_S`: per-model request budget floor in the timeout
  precedence: `--request-timeout` > model `request_timeout_s` >
  engine provider profile > global `request_timeout_s` >
  `ZODER_TIMEOUT_S` > built-in default
  (`main.rs:effective_request_timeout_s_for_model`).
- `ZODER_QUEUE_TIMEOUT_S`: bound on waiting for a provider turn
  (`config.rs:Provider` queue docs).
- Provider `Retry-After` values are honored up to 60 seconds; the normal retry
  budget and provider ladder handle further failures after that wait.
- `ZODER_NO_PROGRESS_S`: loop idle watchdog in seconds (default 600); `0`
  disables the watchdog. A run is idle when no provider bytes or tool/child
  activity arrives (`agentic.rs`, `main.rs`).
- `ZODER_TOOL_MAX_S`: maximum continuous watchdog suspension while tools are
  pending (default 1800 s); `0` means unbounded suspension (`agentic.rs`).
- `ZODER_LEDGER_LOCK_TIMEOUT_S`: bound, in seconds, on waiting for the
  ledger's `ledger.jsonl.lock` advisory lock (`flock(2)`, which has no
  timeout of its own). Refuses to wait for ever for an exclusive or
  shared lock: the acquisition polls every 5 ms, backing off to 100 ms,
  and fails with `timed out after Ns waiting for the ledger lock at
  <path> ...` instead of hanging. Unset or empty: 30 s default. `0`:
  unbounded — wait indefinitely, the pre-2026-11 behaviour. A value that
  is not a number of seconds falls back to the 30 s default with a
  warning. An uncontended lock is still taken on the first attempt, so
  the bound costs nothing in the normal case
  (`ledger.rs:LEDGER_LOCK_TIMEOUT_ENV`, `lock_bounded`).
- `ACP_SESSION_LOCK_TIMEOUT_S`: the same bound for the engine-session
  store's `engine_sessions.json.lock` (`session_store.rs:LOCK_TIMEOUT_ENV`,
  `lock_exclusive_bounded` — `acp-client` is engine-agnostic, so it keeps
  its own variable). Default 30 s; `0` is unbounded.
- `ZODER_PRICING_SOURCE=file`: installed pricing files are
  authoritative, never re-pulled (`config.rs:Config::pricing`,
  `PricingConfig`).
- `ZODER_UPDATE_CHECK_RETRY_S`: seconds before a FAILED release-update
  check is retried (default 900). The failure is cached under
  `$ZODER_HOME`, so an offline or air-gapped host keeps one early,
  short-budgeted attempt per interval instead of re-attempting the
  network on every command (`update.rs:failure_retry_interval`,
  `DEFAULT_FAILURE_RETRY`). `ZODER_NO_UPDATE_CHECK=1` opts out
  entirely.

## CLI route flags

- `--allowed-routes provider=model,...`: pin the author chain
  (`agentic.rs` route resolution).
- `--reviewer-allowed-routes provider=model,...`: pin the reviewer
  chain; required whenever `--reviewer-pool-routes` is used
  (`agentic.rs` reviewer-pool setup).
- `--reviewer-pool-routes provider=model,...`: secondary-only pool.
  The primary reviewer (chain head) is preserved and every other
  candidate is replaced by healthy pool members: the ones verified in
  the last hour first, ranked by latency, then the ones last verified
  earlier, in the configured order. A reviewer pool primary must not be an author route, and
  the secondary pool must contain neither the primary nor any author
  route (`agentic.rs` reviewer-pool setup).

## Unwired hooks

`ProfileDefaults` (`crates/zoder-core/src/config.rs`) carries profile-dependent
accessors that are intentionally unwired: no production path consults them
today. Each entry names the accessor so a future wiring change has a documented
baseline to update.

- `fleet_pull_updates` (`config.rs:ProfileDefaults::fleet_pull_updates`) —
  fleet-driven update pulling. The release check runs on every profile
  regardless; the accessor is hook-only.
- `terse_io` (`config.rs:ProfileDefaults::terse_io`) — terse agent I/O.
  Hook-only; fleet output token bounding and standalone fuller output are the
  intended behavior when a path is wired to it.
- `cost_backstop_monthly_usd` (`config.rs:ProfileDefaults::cost_backstop_monthly_usd`) —
  suggested monthly spend backstop for a fresh standalone install. Hook-only;
  the shipped standalone template carries the matching `[budget]` value.
- `reviewer_pool_default` (`config.rs:ProfileDefaults::reviewer_pool_default`) —
  secondary reviewer pool as a fleet default. Hook-only; the pool is opt-in via
  `--reviewer-pool-routes` on both profiles.

## Scratch Management

Automatic scratch directory management prevents leaked work directories from completed runs.

### Configuration

```toml
[scratch]
# Root directory for scratch spaces (default: ~/.zoder/scratch)
# Must be an absolute path (or start with ~), resolve on disk, and
# canonicalize: symlinked ancestors are resolved before the root is
# recorded. Relative paths, '.', '..', '/', and missing paths are refused.
# Must not be on tmpfs or inside a git work tree.
root = "~/.zoder/scratch"

# Maximum bytes per run before abort (0 = unlimited, default: 0)
# Fleet deployments typically set 20 GiB (21474836480)
cap_bytes = 0

# Hours to keep failed runs with uncommitted work (default: 24)
keep_failed_hours = 24

# Seconds before a lease is considered stale (default: 600)
stale_after_s = 600

# Backend: "auto" (detect), "plain"/"dir", or "btrfs" (default: auto)
backend = "auto"

# Sweep time budget in seconds (default: 30)
sweep_budget_s = 30
```

### Environment Variables

- `ZODER_SCRATCH_ROOT`: Override scratch root directory (same absolute-path
  and canonicalization rules as `[scratch] root`)
- `HIVE_JOB_ID` or `ZODER_JOB_ID`: Job identifier for lease tracking

### CLI Commands

```bash
# List active scratch directories
zoder scratch ls [--json]

# Show usage statistics
zoder scratch usage

# Show scratch status (volume tracking, runs, last operations)
zoder scratch status [--json]

# Reap old scratch directories
zoder scratch reap [--dry-run] [--older-than DUR] [--root PATH] [--leases-only]

# Reap scratch space at a given intensity level (Hive protocol v1)
zoder scratch reap-command --level <normal|preemptive|emergency> \
    [--target-free-pct N] [--older-than DUR] [--command-id ID]
```

### Behavior

> **Scope note (round 2):** the `zoder scratch` CLI (`ls`/`usage`/`status`/`reap`/`reap-command`)
> is wired end to end: each subcommand dispatches from
> `crates/zoder-cli/src/main.rs` (`Some(Cmd::Scratch { cmd })`) to
> `zoder-cli/src/scratch_cli.rs::run_scratch_command` against the `[scratch]` config block and the
> `ScratchDir`/`ScratchManager` library, with unit tests in `scratch_cli.rs`.
>
> What remains is run-path integration, not CLI behavior: scratch construction/disposal is not
> hooked into the `loop`/`exec` run entry points, and the scratch block is not written to the run
> ledger. Follow-up wiring work is (1) construct a `ScratchDir` for each run, (2) dispose it at run
> end, and (3) record the scratch block in the ledger so `status`/`reap-command` can attribute
> directories to runs in production. Until then no production run path constructs a `ScratchDir`,
> so only the CLI subcommands and tests exercise the module. The bullets below describe the
> implemented library behavior, not yet a live run-completion hook.

1. **Automatic Cleanup (library)**: A `ScratchDir` handle renames its directory into `.trash` when
   `dispose` is called; the removal finishes in the background. The run entry points are not wired
   yet (see the scope note above).
2. **Keep on Failure**: A failed run with uncommitted work can be kept under `.keep` for
   `keep_failed_hours`; keeps age from the moment they were kept.
3. **Lease Tracking**: Each scratch dir has a lease file with pid, heartbeat, and state.
4. **Dead Lease Sweeping**: Stale leases (pid gone AND heartbeat old) are automatically reaped.
   Foreign-host leases (a root shared between machines) are NEVER reaped by local pid liveness;
   they are only reaped when their heartbeat is stale far beyond the window (3x the stale
   window), the one signal a shared root can safely act on.
5. **Crash Safety**: Atomic rename to trash ensures instant disposal even with large directories.
   Lease read-modify-write cycles run under an exclusive `flock` on a `.lock` companion file, so
   the heartbeat thread, manual heartbeats, and state transitions can never interleave. A failed
   transition rolls its claim back so a retry repeats the filesystem step instead of reporting a
   false success.
6. **tmpfs Rejection**: Scratch roots on tmpfs/ramfs are refused to prevent data loss. The root
   is validated BEFORE any directory is created (a not-yet-created root is checked against its
   nearest existing ancestor), so a refused root never leaves a partial directory behind. The
   directory name is `<id>-<purpose>`, so id and purpose must each be a single safe path segment
   (no `/`, `..`, or leading dot).
7. **Heartbeat Lifecycle**: The heartbeat thread waits on a condvar (no polling), wakes
   immediately when the handle settles, and its final read-modify-write completes under the
   lease flock before the terminal state is recorded. A dropped handle records a FAILURE, never
   a success.
8. **Unified Transition Outcomes**: The heartbeat read-modify-write
   (`ScratchDir::check_lease_transition`), the compare-exchange claim behind
   `dispose`/`keep` (`ScratchDir::claim_transition`), and background-removal
   errors (`LeaseTransitionOutcome::from_removal_error`) classify through one
   shared `LeaseTransitionOutcome` enum: `Adopted`, `Terminal`,
   `OwnershipLost`, `Cancelled`, `Failed`, or `InProgress`. Callers get
   identical semantics from every transition path; a chain carrying the typed
   `ScratchRemovalCancelled` marker (what `is_removal_cancelled` detects)
   maps to `Cancelled` rather than to a genuine failure.
9. **Keep TTL**: Keeps age from the moment they were KEPT (`kept_unix` in the lease), not from
   when the run started; a long run kept at the end is not reaped immediately.

### Backend

`[scratch] backend` is honored: `auto` (the default) selects the btrfs subvolume backend when the
root sits on btrfs and the `btrfs` binary is present, otherwise plain directories; `plain` (alias
`dir`) and `btrfs` force a backend. An unknown value is a configuration error.

### Ledger Integration (library, later job wires the run path)

`ScratchDir::ledger_entry` returns the fields of one scratch directory for a run ledger. The
`loop`/`exec` entry points do not yet insert this into the ledger; a later job does. The shape it
emits is:

```json
{
  "dir": "/home/user/.zoder/scratch/abc123-build",
  "backend": "plain",
  "peak_bytes": 1073741824,
  "disposed_ms": 125,
  "disposition": "success"
}
```

