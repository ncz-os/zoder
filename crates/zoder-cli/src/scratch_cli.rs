//! Scratch management CLI commands.

use anyhow::{Context, Result};
use clap::Subcommand;
use std::fs;
use std::path::{Path, PathBuf};
use zoder_core::scratch::ScratchManager;

#[derive(Subcommand, Clone)]
pub enum ScratchCommand {
    /// List scratch directories
    Ls {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show scratch usage statistics
    Usage,
    /// Reap old scratch directories
    Reap {
        /// Dry run (show what would be reaped)
        #[arg(long)]
        dry_run: bool,
        /// Only reap directories older than duration (e.g., "24h", "7d")
        #[arg(long)]
        older_than: Option<String>,
        /// Override scratch root path
        #[arg(long)]
        root: Option<PathBuf>,
        /// Only reap directories with a dead lease (pid gone AND heartbeat
        /// stale). Skips trash completion and keep expiration. Useful for
        /// reapers that want to clean up crashed runs without touching
        /// completed or kept directories.
        #[arg(long)]
        leases_only: bool,
    },
    /// Show scratch status (volume tracking, runs, last operations)
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Reap scratch space at a given intensity level (Hive protocol v1)
    ReapCommand {
        /// Intensity level: normal, preemptive, or emergency
        #[arg(long)]
        level: String,
        /// Target free space percentage
        #[arg(long)]
        target_free_pct: Option<u32>,
        /// Only reap directories older than duration
        #[arg(long)]
        older_than: Option<String>,
        /// Command ID for tracking (used by command watcher)
        #[arg(long)]
        command_id: Option<String>,
    },
}

/// Execute a scratch CLI command.
///
/// Returns the process exit code the caller should use: 0 for the ordinary
/// commands, and for `reap-command` the code the reap resolved to (0 done,
/// 3 partial, 4 refused). The caller performs the actual process exit so this
/// function never terminates the process from inside an async call stack.
pub async fn run_scratch_command(command: ScratchCommand) -> Result<i32> {
    let exit_code = match command {
        ScratchCommand::Ls { json } => {
            let root = get_scratch_root()?;
            list_scratch_dirs(&root, json)?;
            0
        }
        ScratchCommand::Usage => {
            let root = get_scratch_root()?;
            show_usage(&root)?;
            0
        }
        ScratchCommand::Reap {
            dry_run,
            older_than,
            root,
            leases_only,
        } => {
            // Parse older_than duration if provided
            let older_than_secs = match older_than {
                Some(ref dur_str) => Some(parse_duration(dur_str)?),
                None => None,
            };

            // Every knob comes from the `[scratch]` config block when
            // present; an unparseable config falls back to the built-in
            // defaults rather than bricking the command. The explicit
            // `--root` flag wins over the config root.
            let scratch_cfg = match zoder_core::config::Config::load_unvalidated() {
                Ok(cfg) => cfg.scratch,
                Err(_) => zoder_core::config::ScratchConfig::default(),
            };
            let manager = match root {
                Some(explicit) => {
                    ScratchManager::from_scratch_config_with_root(&scratch_cfg, explicit)?
                }
                None => ScratchManager::from_scratch_config(&scratch_cfg)?,
            };
            let report = if leases_only {
                manager.sweep_leases_only(dry_run, older_than_secs)?
            } else {
                manager.sweep(dry_run, older_than_secs)?
            };

            println!("Sweep complete:");
            if leases_only {
                println!("  Dead leases disposed: {}", report.dead_leases_disposed);
                println!("  Bytes freed: {}", report.bytes_freed);
            } else {
                println!("  Trash completed: {}", report.trash_completed);
                println!("  Dead leases disposed: {}", report.dead_leases_disposed);
                println!("  Keeps expired: {}", report.keeps_expired);
                println!("  Bytes freed: {}", report.bytes_freed);
            }
            0
        }
        ScratchCommand::Status { json } => {
            let root = get_scratch_root()?;
            show_status(&root, json)?;
            0
        }
        ScratchCommand::ReapCommand {
            level,
            target_free_pct,
            older_than,
            command_id,
        } => {
            let root = get_scratch_root()?;
            let older_than_secs = match older_than {
                Some(ref dur_str) => Some(parse_duration(dur_str)?),
                None => None,
            };

            execute_reap_command(
                &root,
                &level,
                target_free_pct,
                older_than_secs,
                command_id.as_deref(),
            )?
        }
    };

    Ok(exit_code)
}

/// Get the scratch root directory
fn get_scratch_root() -> Result<PathBuf> {
    // Environment override first (tests and operators point it at an
    // on-disk workspace; `/tmp` is tmpfs on most hosts).
    if let Ok(root) = std::env::var("ZODER_SCRATCH_ROOT") {
        return Ok(PathBuf::from(root));
    }

    // The `[scratch]` config block: its `root` field (with `~` expanded)
    // wins over the built-in default. An unparseable config falls through
    // to the default rather than bricking the command.
    if let Ok(config) = zoder_core::config::Config::load_unvalidated() {
        if let Some(root) = config.scratch.root.as_deref() {
            return zoder_core::scratch::expand_scratch_root(root);
        }
    }

    // Default: ~/.zoder/scratch
    Ok(zoder_core::config::Config::home().join("scratch"))
}

/// Parse duration string (e.g., "24h", "7d", "30m")
fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim();

    if let Some(num_str) = s.strip_suffix('h') {
        let hours: u64 = num_str.parse().context("invalid hours in duration")?;
        Ok(hours * 3600)
    } else if let Some(num_str) = s.strip_suffix('d') {
        let days: u64 = num_str.parse().context("invalid days in duration")?;
        Ok(days * 86400)
    } else if let Some(num_str) = s.strip_suffix('m') {
        let mins: u64 = num_str.parse().context("invalid minutes in duration")?;
        Ok(mins * 60)
    } else if let Some(num_str) = s.strip_suffix('s') {
        let secs: u64 = num_str.parse().context("invalid seconds in duration")?;
        Ok(secs)
    } else {
        // Try parsing as plain seconds
        let secs: u64 = s
            .parse()
            .context("invalid duration format (use Nh, Nd, Nm, Ns, or plain seconds)")?;
        Ok(secs)
    }
}

/// One scratch directory row, shared by the text and JSON printers.
struct ScratchRow {
    path: PathBuf,
    name: String,
    purpose: String,
    pid: u64,
    lease: serde_json::Value,
}

/// Collect the scratch directory rows under `root` (dot directories and
/// directories without a lease are skipped), in a stable name order.
fn collect_scratch_rows(root: &PathBuf) -> Result<Vec<ScratchRow>> {
    let mut rows = Vec::new();

    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();

        if !path.is_dir() {
            continue;
        }

        if let Some(file_name) = path.file_name() {
            if file_name.to_string_lossy().starts_with('.') {
                continue;
            }
        }

        let lease_path = path.join(".zoder-scratch.json");
        if !lease_path.exists() {
            continue;
        }

        let content = std::fs::read_to_string(&lease_path)?;
        let lease: serde_json::Value = serde_json::from_str(&content)
            .with_context(|| format!("failed to parse lease in {}", path.display()))?;

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let purpose = lease
            .get("purpose")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let pid = lease.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
        rows.push(ScratchRow {
            path,
            name,
            purpose,
            pid,
            lease,
        });
    }

    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// Render the `ls` output into `out` (no printing), so both the command
/// and its tests produce byte-identical text.
///
/// Both modes go through one collected row list, so the text printer's
/// empty message is driven by the same count that produced the rows (the
/// old code pushed only in the JSON branch and then printed "No scratch
/// directories found" after real text rows).
fn render_list(root: &PathBuf, json: bool, out: &mut String) -> Result<()> {
    if !root.exists() {
        out.push_str(if json {
            "[]\n"
        } else {
            "No scratch directories found\n"
        });
        return Ok(());
    }

    let rows = collect_scratch_rows(root)?;

    if json {
        let entries: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| serde_json::json!({ "path": row.path, "lease": row.lease }))
            .collect();
        out.push_str(&serde_json::to_string_pretty(&entries)?);
        out.push('\n');
    } else if rows.is_empty() {
        out.push_str("No scratch directories found\n");
    } else {
        for row in &rows {
            out.push_str(&format!(
                "{}: {} (pid {})\n",
                row.name, row.purpose, row.pid
            ));
        }
    }

    Ok(())
}

/// List scratch directories (prints [`render_list`]).
fn list_scratch_dirs(root: &PathBuf, json: bool) -> Result<()> {
    let mut out = String::new();
    render_list(root, json, &mut out)?;
    print!("{out}");
    Ok(())
}

/// Render the `usage` report into `out` (no printing), so the command and
/// its tests share one formatter.
fn render_usage(root: &PathBuf, out: &mut String) -> Result<()> {
    if !root.exists() {
        out.push_str(&format!("No scratch root at {}\n", root.display()));
        return Ok(());
    }

    let total_size = calculate_dir_size(root)?;

    out.push_str("Scratch usage:\n");
    out.push_str(&format!("  Root: {}\n", root.display()));
    out.push_str(&format!(
        "  Total size: {} bytes ({} MiB)\n",
        total_size,
        total_size as f64 / 1_048_576.0
    ));

    // Count by state
    let mut running = 0;
    let mut done = 0;
    let mut failed = 0;
    let mut kept = 0;

    // Live directories sit directly under the root (dot dirs like `.trash`
    // and `.keep` are skipped here).
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();

        if !path.is_dir() {
            continue;
        }
        if let Some(file_name) = path.file_name() {
            if file_name.to_string_lossy().starts_with('.') {
                continue;
            }
        }

        let lease_path = path.join(".zoder-scratch.json");
        if !lease_path.exists() {
            continue;
        }
        let content = std::fs::read_to_string(&lease_path)?;
        if let Ok(lease) = serde_json::from_str::<serde_json::Value>(&content) {
            match lease.get("state").and_then(|v| v.as_str()) {
                Some("running") => running += 1,
                Some("done") => done += 1,
                Some("failed") => failed += 1,
                Some("kept") => kept += 1,
                _ => {}
            }
        }
    }

    // Kept runs live under `.keep` (each entry renamed with a unique suffix),
    // not directly under the root, so the loop above never sees them. Count
    // every kept directory entry there.
    let keep_dir = root.join(".keep");
    if keep_dir.is_dir() {
        for entry in std::fs::read_dir(&keep_dir)? {
            if entry?.path().is_dir() {
                kept += 1;
            }
        }
    }

    out.push_str("\nBy state:\n");
    out.push_str(&format!("  Running: {running}\n"));
    out.push_str(&format!("  Done: {done}\n"));
    out.push_str(&format!("  Failed: {failed}\n"));
    out.push_str(&format!("  Kept: {kept}\n"));

    Ok(())
}

/// Show usage statistics (prints [`render_usage`]).
fn show_usage(root: &PathBuf) -> Result<()> {
    let mut out = String::new();
    render_usage(root, &mut out)?;
    print!("{out}");
    Ok(())
}

/// Show scratch status (prints [`render_status`]).
fn show_status(root: &Path, json: bool) -> Result<()> {
    let mut out = String::new();
    render_status(root, json, &mut out)?;
    print!("{out}");
    Ok(())
}

/// Render the `status` report into `out` (no printing), so the command and
/// its tests share one formatter.
fn render_status(root: &Path, json: bool, out: &mut String) -> Result<()> {
    use zoder_core::scratch_status::ScratchStatus;

    // Recompute live statistics from disk instead of returning a possibly
    // stale `.status.json`. The previously recorded `last_command` is
    // carried over so the reported last operation is not lost. A refresh
    // failure falls back to whatever was on disk rather than erroring the
    // read-only status command.
    //
    // The lock is held for the ENTIRE read-refresh-(save) cycle, never
    // dropped before the refresh: the lock is what makes the read-modify-
    // write atomic against a concurrent reap command. The lock is taken
    // non-blocking (`try_lock`): a status read must never queue behind a
    // running command (up to the 15-minute reap wait).
    //
    // Two cases, both safe:
    // - A reap command HOLDS the lock (`reap_lock.is_some()`): the status
    //   is recomputed in memory and reported, but NOT persisted, so the
    //   command's recorded id (written to the same file) can never be
    //   overwritten by this read.
    // - The lock is FREE: the whole read-refresh-save cycle runs under the
    //   lock, so no other writer can interleave, and the refreshed stats
    //   are persisted.
    let reap_lock = zoder_core::scratch_status::try_lock_reap_command(root)?;
    let mut status = if root.join(".status.json").exists() {
        ScratchStatus::load(root)?
    } else {
        ScratchStatus::new(root)?
    };
    // `update` recomputes and saves; `refresh` recomputes in memory only.
    // A command holding the lock gets the in-memory path (no save); a free
    // lock gets the persisting path, all under the lock.
    let refreshed = if reap_lock.is_some() {
        status.update(root)
    } else {
        status.refresh(root)
    };
    if let Err(e) = refreshed {
        eprintln!("warning: failed to refresh scratch status: {}", e);
    }
    // The lock guard is dropped HERE, after the refresh/save cycle, so the
    // lock is held across the whole read-modify-write.
    drop(reap_lock);

    if json {
        out.push_str(&serde_json::to_string_pretty(&status)?);
        out.push('\n');
    } else {
        out.push_str(&format!("Scratch status at {}\n", root.display()));
        out.push_str(&format!("  Updated: {}\n", status.updated_at));
        out.push_str(&format!("  Filesystem: {}\n", status.fs));
        out.push_str(&format!("  Backend: {}\n", status.backend));
        out.push_str(&format!("  Total: {} bytes\n", status.total_bytes));
        out.push_str(&format!("  Free: {} bytes\n", status.free_bytes));
        out.push_str(&format!("  Used: {:.1}%\n", status.used_pct));
        out.push_str(&format!("  Inodes used: {:.1}%\n", status.inodes_used_pct));
        out.push_str(&format!("\nRuns ({}):\n", status.runs.len()));
        for run in &status.runs {
            out.push_str(&format!(
                "  {} - {} ({} bytes, {})\n",
                run.job_id.as_deref().unwrap_or("unknown"),
                run.purpose,
                run.bytes,
                run.state
            ));
        }
        out.push_str("\nStorage breakdown:\n");
        out.push_str(&format!("  Run bytes: {}\n", status.run_bytes));
        out.push_str(&format!("  Trash bytes: {}\n", status.trash_bytes));
        out.push_str(&format!("  Keep bytes: {}\n", status.keep_bytes));

        if let Some(ref cmd) = status.last_command {
            out.push_str("\nLast command:\n");
            out.push_str(&format!("  ID: {}\n", cmd.id));
            out.push_str(&format!("  Level: {}\n", cmd.level));
            out.push_str(&format!("  Status: {}\n", cmd.status));
            out.push_str(&format!("  Freed: {} bytes\n", cmd.freed_bytes));
            out.push_str(&format!("  Detail: {}\n", cmd.detail));
        }
    }

    Ok(())
}

/// Execute a reap command at the specified level. Returns exit code (0=done, 3=partial, 4=refused).
fn execute_reap_command(
    root: &Path,
    level: &str,
    target_free_pct: Option<u32>,
    older_than_secs: Option<u64>,
    command_id: Option<&str>,
) -> Result<i32> {
    use std::time::{SystemTime, UNIX_EPOCH};
    use zoder_core::scratch_status::{LastCommand, ScratchStatus};

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // A bad level or id is a usage error (the command never ran), reported as
    // an error rather than as the protocol's "refused" outcome (exit 4).
    if level != "normal" && level != "preemptive" && level != "emergency" {
        anyhow::bail!(
            "invalid level: {} (expected normal, preemptive, or emergency)",
            level
        );
    }
    if let Some(cmd_id) = command_id {
        zoder_core::scratch_status::validate_command_id(cmd_id)?;
    }

    // One reap command per root at a time: the honored-id check, the sweep
    // and the recording of the id are one unit, so a retry racing the
    // original waits here and then replays the recorded result instead of
    // sweeping a second time or overwriting the first result.
    let _reap_lock = zoder_core::scratch_status::lock_reap_command(root)?;

    // Load or create status
    let mut status = if root.join(".status.json").exists() {
        ScratchStatus::load(root)?
    } else {
        ScratchStatus::new(root)?
    };

    // Refresh the live filesystem statistics BEFORE the idempotence check
    // and before any decision that reads free space. The status file can
    // carry stale `total_bytes`/`free_bytes` (written by an earlier command
    // or a crash); deciding "already honored, report current_free_pct" or
    // the refuse-new lifecycle from stale totals would report a wrong free
    // percentage. A refresh failure here is not fatal: the stored values
    // are the fallback, and the post-sweep refresh re-reads them anyway.
    if let Err(e) = status.compute_filesystem_stats(root) {
        eprintln!("warning: could not read filesystem stats: {}", e);
    }

    // Check for command idempotence: if command_id was already honored, do
    // not sweep again. Still refresh the filesystem statistics and persist
    // them so the reported free space is truthful and `.status.json` is not
    // left stale (a retry must not look completely full), and map the stored
    // status through the same done/partial/other exit codes as a fresh run so
    // a retried partial command keeps exit 3.
    if let Some(cmd_id) = command_id {
        if let Some(last_cmd) = status.last_command.clone() {
            if last_cmd.id == cmd_id {
                eprintln!("Command {} already honored, skipping", cmd_id);

                // Refresh and persist live stats, keeping the recorded
                // `last_command`. If the refresh fails (e.g. a transient
                // statvfs error) fall back to the stored values rather than
                // reporting 0% free, which would read as "completely full".
                let stats_ok = status.update(root).is_ok();
                if !stats_ok && status.total_bytes == 0 {
                    // No usable stored totals either: say unknown, not full.
                    eprintln!(
                        "warning: could not refresh scratch free-space stats for command {}",
                        cmd_id
                    );
                }
                // Unknown totals report null, never 0 (which reads as full).
                let current_free_pct: Option<u32> = if status.total_bytes > 0 {
                    Some(((status.free_bytes as f64 / status.total_bytes as f64) * 100.0) as u32)
                } else {
                    None
                };
                let target_pct = target_free_pct.unwrap_or(25);

                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "command_id": cmd_id,
                        "level": last_cmd.level,
                        "freed_bytes": last_cmd.freed_bytes,
                        "status": last_cmd.status,
                        "already_honored": true,
                        "current_free_pct": current_free_pct,
                        "target_free_pct": target_pct,
                    }))?
                );

                return Ok(exit_code_for_status(&last_cmd.status));
            }
        }
    }

    // Refresh filesystem stats BEFORE making decisions about refuse-new
    status.compute_filesystem_stats(root)?;
    status.detect_filesystem(root)?;

    let refuse_new_path = root.join(".refuse-new");
    let target_pct = target_free_pct.unwrap_or(25);

    // Execute sweep based on level (always sweep, even in emergency mode)
    let scratch_cfg = match zoder_core::config::Config::load_unvalidated() {
        Ok(cfg) => cfg.scratch,
        Err(_) => zoder_core::config::ScratchConfig::default(),
    };

    let manager = ScratchManager::from_scratch_config_with_root(&scratch_cfg, root.to_path_buf())?;
    let report = manager.sweep(false, older_than_secs)?;

    // For preemptive and emergency, run one extra pass over `.trash` to
    // finish disposed runs at once. Finished runs are NOT live directories:
    // `ScratchDir::do_dispose` writes the `done`/`failed` terminal state only
    // AFTER renaming the directory into `.trash`, and the sweep above already
    // finishes `.trash`. This pass therefore only disposes an aged `.trash`
    // entry that the sweep's own `older_than` filter held back; it never
    // touches a live directory.
    //
    // Age source: the DISPOSAL time, not the run start. A `.trash` entry is
    // aged from its terminal `heartbeat_unix`, which `do_dispose` stamps at
    // the moment the run was disposed (moved into `.trash`) — that is the
    // "moment they were disposed" the protocol documents for aged-trash
    // finishing. `start_unix` (when the run BEGAN) is deliberately NOT used:
    // a long run disposed one minute ago is still fresh trash and must not
    // be reaped just because it started long ago. An entry without a
    // trustworthy timestamp is left alone.
    let mut extra_freed = 0u64;
    let mut finished_runs_disposed = 0u64;

    if level == "preemptive" || level == "emergency" {
        // Use the provided older_than_secs, or default to 2 hours (7200 seconds)
        let min_age = older_than_secs.unwrap_or(7200);
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let trash_dir = root.join(".trash");
        // Tolerate a read_dir failure on the whole directory (the sweep
        // already finished trash) rather than aborting the command, and skip
        // any single unreadable entry.
        let trash_entries = if trash_dir.is_dir() {
            match fs::read_dir(&trash_dir) {
                Ok(entries) => Some(entries),
                Err(e) => {
                    eprintln!("warning: could not read {}: {}", trash_dir.display(), e);
                    None
                }
            }
        } else {
            None
        };
        if let Some(entries) = trash_entries {
            // `flatten` skips an entry the read failed on.
            for entry in entries.flatten() {
                let path = entry.path();

                // Skip symlinks and non-directories
                if path.is_symlink() || !path.is_dir() {
                    continue;
                }

                let lease_path = path.join(".zoder-scratch.json");
                if !lease_path.exists() {
                    continue;
                }

                let Ok(content) = fs::read_to_string(&lease_path) else {
                    continue;
                };
                let Ok(lease) = serde_json::from_str::<serde_json::Value>(&content) else {
                    continue;
                };

                let state = lease.get("state").and_then(|v| v.as_str()).unwrap_or("");

                // Age from the terminal time (heartbeat_unix is refreshed to
                // the moment of disposal). A missing timestamp means the age
                // is unknown, so leave the entry for a later sweep rather
                // than treating it as ancient.
                let terminal_unix = lease.get("heartbeat_unix").and_then(|v| v.as_u64());
                let age = match terminal_unix {
                    Some(ts) => now_ts.saturating_sub(ts),
                    None => continue,
                };

                // Only dispose done/failed runs older than min_age
                if (state == "done" || state == "failed") && age >= min_age {
                    // Measure size BEFORE deletion
                    let size = ScratchManager::dir_size_public(&path).unwrap_or(0);

                    // Delete the directory
                    match fs::remove_dir_all(&path) {
                        Ok(()) => {
                            extra_freed = extra_freed.saturating_add(size);
                            finished_runs_disposed += 1;
                        }
                        Err(e) => eprintln!("warning: could not remove {}: {}", path.display(), e),
                    }
                }
            }
        }
    }

    // After sweep, refresh stats. A refresh failure (e.g. a transient
    // statvfs error) must NOT abort the command before it records
    // `last_command`: doing so would leave a retry with no honored id and
    // make it sweep again. Warn and keep whatever stats we already have.
    //
    // The free-space numbers drive the `.refuse-new` decision, so when the
    // full refresh fails (an unreadable run entry, say) re-read the
    // filesystem figures alone; if even that fails the post-sweep free space
    // is unknown and `.refuse-new` is left as it is.
    let mut stats_fresh = true;
    if let Err(e) = status.update(root) {
        eprintln!(
            "warning: failed to refresh scratch status after sweep: {}",
            e
        );
        stats_fresh = status.compute_filesystem_stats(root).is_ok();
    }

    let total_freed = report.bytes_freed.saturating_add(extra_freed);
    let current_free_pct = if status.total_bytes > 0 {
        ((status.free_bytes as f64 / status.total_bytes as f64) * 100.0) as u32
    } else {
        0
    };
    let free_pct_known = (stats_fresh && status.total_bytes > 0).then_some(current_free_pct);

    // Manage refuse-new based on emergency state and current free space
    // Emergency mode: create refuse-new if below target, remove if recovered
    // Non-emergency: remove refuse-new if it exists and space has recovered
    match refuse_new_action(level, free_pct_known, target_pct, refuse_new_path.exists()) {
        RefuseNew::Create => fs::write(&refuse_new_path, format!("Created at {}\n", now))?,
        RefuseNew::Remove => fs::remove_file(&refuse_new_path)?,
        RefuseNew::Keep => {}
    }

    // Determine command status based on whether goals were met (unknown free
    // space cannot meet a target)
    let target_met = free_pct_known.is_some_and(|pct| pct >= target_pct);
    let cmd_status = if total_freed > 0 && target_met {
        "done"
    } else if total_freed > 0 {
        // Freed some space but didn't reach target
        "partial"
    } else {
        // Nothing freed - could be done (nothing to do) or failed
        // Check if there was anything to reap
        if report.trash_completed == 0
            && report.dead_leases_disposed == 0
            && report.keeps_expired == 0
            && finished_runs_disposed == 0
        {
            "done" // Nothing to reap, so we're done
        } else {
            "partial" // Something was reaped but target not met
        }
    };

    // Record last command if command_id provided
    if let Some(cmd_id) = command_id {
        status.last_command = Some(LastCommand {
            id: cmd_id.to_string(),
            at: now,
            level: level.to_string(),
            freed_bytes: total_freed,
            status: cmd_status.to_string(),
            detail: format!(
                "Sweep: {} trash, {} dead leases, {} keeps expired, {} finished runs disposed. Free: {} (target {}%)",
                report.trash_completed,
                report.dead_leases_disposed,
                report.keeps_expired,
                finished_runs_disposed,
                free_pct_label(free_pct_known),
                target_pct
            ),
        });
    }

    // Persist the post-sweep stats whether or not an id was given, so
    // `.status.json` is not left stale after a manual reap.
    status.save(root)?;

    // Print JSON line with result
    let result = serde_json::json!({
        "command_id": command_id,
        "level": level,
        "freed_bytes": total_freed,
        "status": cmd_status,
        "trash_completed": report.trash_completed,
        "dead_leases_disposed": report.dead_leases_disposed,
        "keeps_expired": report.keeps_expired,
        "finished_runs_disposed": finished_runs_disposed,
        "current_free_pct": free_pct_known,
        "target_free_pct": target_pct,
    });
    println!("{}", serde_json::to_string(&result)?);

    // Determine exit code: 0=done, 3=partial (budget or target not reached), 4=refused
    //
    // Per protocol:
    // - 0 (done): command completed and met target_free_pct, or had nothing to do
    // - 3 (partial): command ran but freed bytes yet target_free_pct not reached
    // - 4 (refused): invalid level, or the command was rejected before execution
    //
    // Emergency mode does NOT change the exit code semantics: if the sweep ran
    // but failed to reach target, that is "partial" (3), not "refused" (4).
    // The .refuse-new file (created above) gates NEW scratch dir creation
    // separately; the exit code reflects command execution outcome.
    let exit_code = exit_code_for_status(cmd_status);

    Ok(exit_code)
}

/// Render a free-space percentage for the recorded detail line; unknown
/// space reads "unknown", never 0% (which reads as a full disk).
fn free_pct_label(free_pct: Option<u32>) -> String {
    free_pct.map_or_else(|| "unknown".to_string(), |pct| format!("{pct}%"))
}

/// What a reap command does to the `.refuse-new` marker.
#[derive(Debug, PartialEq, Eq)]
enum RefuseNew {
    Create,
    Remove,
    Keep,
}

/// Decide the `.refuse-new` action. The marker is an EMERGENCY-mode-only
/// mechanism (per the documented protocol): emergency creates it below the
/// target and removes it once space has recovered. No other level ever
/// creates OR removes it — a normal or preemptive reap must not lift a block
/// a previous emergency command placed. Unknown free space (`None`) changes
/// nothing: a failed stats read must neither block scratch creation nor lift
/// a block.
fn refuse_new_action(
    level: &str,
    free_pct: Option<u32>,
    target_pct: u32,
    exists: bool,
) -> RefuseNew {
    if level != "emergency" {
        // Only emergency mode manages `.refuse-new`; every other level
        // leaves the marker exactly as it is.
        return RefuseNew::Keep;
    }
    let Some(pct) = free_pct else {
        return RefuseNew::Keep;
    };
    match (pct < target_pct, exists) {
        (true, false) => RefuseNew::Create,
        (false, true) => RefuseNew::Remove,
        _ => RefuseNew::Keep,
    }
}

/// Map a stored command status (done/partial/refused/other) to its process
/// exit code. Shared by the fresh-run path and the already-honored replay so
/// a retry reports the same outcome the first run did.
///
/// The protocol defines exactly three outcome codes: 0 (done), 3 (partial)
/// and 4 (refused — the command was rejected BEFORE execution, e.g. an
/// invalid level or id). A stored status that is none of those is NOT a
/// protocol refusal: it means the status file is corrupt or carries a value
/// this build does not know. That is a data problem, reported as exit 1
/// (generic error) so a caller can never mistake corruption for "the command
/// was refused" and re-issue it forever.
fn exit_code_for_status(status: &str) -> i32 {
    match status {
        "done" => 0,
        "partial" => 3,
        "refused" => 4,
        _ => 1,
    }
}

/// Calculate directory size recursively with depth limit
fn calculate_dir_size(path: &PathBuf) -> Result<u64> {
    fn size_recursive(path: &PathBuf, depth: u32) -> Result<u64> {
        if depth > 50 {
            return Ok(0);
        }

        let mut size = 0;

        if path.is_file() {
            return Ok(std::fs::metadata(path)?.len());
        }

        if path.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();

                if path.is_symlink() {
                    continue;
                }

                if path.is_dir() {
                    size += size_recursive(&path, depth + 1)?;
                } else if path.is_file() {
                    size += std::fs::metadata(&path)?.len();
                }
            }
        }

        Ok(size)
    }

    size_recursive(path, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp root outside `/tmp` when `$TMPDIR` names an on-disk location
    /// (the fleet verify runner sets it); falls back to the platform temp
    /// dir. The CLI rendering never touches the tmpfs guard, so any writable
    /// directory works here.
    fn temp_root() -> tempfile::TempDir {
        let mut builder = tempfile::Builder::new();
        builder.prefix("zoder-scratch-cli-");
        match std::env::var("TMPDIR").ok().filter(|s| !s.is_empty()) {
            Some(tmpdir) => builder.tempdir_in(tmpdir).expect("temp root under $TMPDIR"),
            None => builder.tempdir().expect("temp root"),
        }
    }

    fn write_lease(dir: &PathBuf, purpose: &str, pid: u64, state: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let lease = serde_json::json!({
            "version": 1,
            "pid": pid,
            "host": "test-host",
            "purpose": purpose,
            "state": state,
        });
        std::fs::write(
            dir.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn ls_text_prints_rows_and_no_empty_message() {
        let root = temp_root().path().to_path_buf();
        write_lease(&root.join("id1-build"), "build", 4242, "running");

        let mut out = String::new();
        render_list(&root, false, &mut out).unwrap();

        assert!(
            out.contains("id1-build: build (pid 4242)"),
            "text mode must print the row: {out:?}"
        );
        assert!(
            !out.contains("No scratch directories found"),
            "text mode must NOT print the empty message when rows exist: {out:?}"
        );
    }

    #[test]
    fn ls_text_empty_root_prints_empty_message() {
        let root = temp_root().path().to_path_buf();
        let mut out = String::new();
        render_list(&root, false, &mut out).unwrap();
        assert!(out.contains("No scratch directories found"), "{out:?}");
    }

    #[test]
    fn ls_json_prints_entries() {
        let root = temp_root().path().to_path_buf();
        write_lease(&root.join("id2-test"), "test", 7, "done");

        let mut out = String::new();
        render_list(&root, true, &mut out).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let arr = parsed.as_array().expect("an array of entries");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["lease"]["purpose"], "test");
        assert_eq!(arr[0]["lease"]["pid"], 7);
    }

    #[test]
    fn ls_json_missing_root_prints_empty_array() {
        let root = temp_root().path().join("does-not-exist");
        let mut out = String::new();
        render_list(&root, true, &mut out).unwrap();
        assert_eq!(out.trim(), "[]");
    }

    #[test]
    fn usage_counts_kept_entries_under_the_keep_directory() {
        let root = temp_root().path().to_path_buf();
        // A live directory (skipped as a dot dir) plus two kept entries
        // under `.keep` (each renamed with a unique suffix).
        write_lease(&root.join("id3-live"), "live", 1, "running");
        std::fs::create_dir_all(root.join(".keep").join("id3-live-kept-1-0")).unwrap();
        std::fs::create_dir_all(root.join(".keep").join("id3-live-kept-1-1")).unwrap();

        let mut out = String::new();
        render_usage(&root, &mut out).unwrap();

        assert!(out.contains("Running: 1"), "{out:?}");
        assert!(
            out.contains("Kept: 2"),
            "the Kept counter must count .keep entries: {out:?}"
        );
    }

    /// Write a `.trash` entry (a disposed run) with a terminal lease whose
    /// `heartbeat_unix` is `terminal_ts`. Pass `None` to omit the field.
    fn write_trash_entry(root: &Path, name: &str, state: &str, terminal_ts: Option<u64>) {
        let dir = root.join(".trash").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("payload.bin"), vec![0u8; 4096]).unwrap();
        let mut lease = serde_json::json!({
            "version": 1,
            "pid": 1234,
            "host": "test-host",
            "start_unix": 1,
            "purpose": "build",
            "state": state,
        });
        if let Some(ts) = terminal_ts {
            lease["heartbeat_unix"] = serde_json::json!(ts);
        }
        std::fs::write(
            dir.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn already_honored_retry_preserves_status_and_does_not_sweep() {
        use zoder_core::scratch_status::{LastCommand, ScratchStatus};

        let guard = temp_root();
        let root = guard.path().to_path_buf();

        // A real dead-lease candidate the sweep WOULD remove if it ran.
        write_lease(&root.join("stale-run"), "build", 999_999, "running");

        // Seed the status file with a partial command already honored.
        let mut status = ScratchStatus::new(&root).unwrap();
        status.last_command = Some(LastCommand {
            id: "cmd-partial".to_string(),
            at: 1000,
            level: "normal".to_string(),
            freed_bytes: 123,
            status: "partial".to_string(),
            detail: "seeded".to_string(),
        });
        status.save(&root).unwrap();

        let dir_still_there = root.join("stale-run").exists();

        let exit =
            execute_reap_command(&root, "normal", Some(25), Some(0), Some("cmd-partial")).unwrap();

        // The retry keeps the original `partial` outcome (exit 3), not success.
        assert_eq!(exit, 3, "a retried partial command must exit 3");

        // No second sweep: the dead-lease candidate is still on disk.
        assert_eq!(
            root.join("stale-run").exists(),
            dir_still_there,
            "an already-honored retry must not sweep the filesystem"
        );

        // The recorded command survives verbatim, but the retry still
        // refreshes the on-disk status so `.status.json` is not left frozen.
        let reloaded = ScratchStatus::load(&root).unwrap();
        let last = reloaded.last_command.clone().unwrap();
        assert_eq!(last.id, "cmd-partial");
        assert_eq!(last.status, "partial");
        assert!(
            reloaded.updated_at >= status.updated_at,
            "a retry must refresh the persisted updated_at timestamp"
        );
        assert!(
            reloaded.total_bytes > 0 && reloaded.free_bytes > 0,
            "the retry must persist live free-space stats, not the seeded zeros"
        );
    }

    #[test]
    fn a_reap_command_waits_while_another_holds_the_root_lock() {
        use zoder_core::scratch_status::{lock_reap_command, ScratchStatus};

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let held = lock_reap_command(&root).unwrap();

        let thread_root = root.clone();
        let handle = std::thread::spawn(move || {
            execute_reap_command(&thread_root, "normal", Some(0), None, Some("cmd-locked"))
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            !handle.is_finished(),
            "the command must wait for the lock, not run beside its holder"
        );
        assert!(
            ScratchStatus::load(&root).unwrap().last_command.is_none(),
            "nothing is recorded while the lock is held elsewhere"
        );

        drop(held);
        let exit = handle.join().unwrap().unwrap();
        assert_eq!(exit, 0);
        let last = ScratchStatus::load(&root).unwrap().last_command.unwrap();
        assert_eq!(last.id, "cmd-locked");
    }

    #[test]
    fn concurrent_commands_with_one_id_record_one_result_and_a_readable_status() {
        use zoder_core::scratch_status::ScratchStatus;

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        // A foreign-host lease whose heartbeat is stale far beyond the window:
        // the sweep reaps it, so exactly one run has real work to record.
        let stale = root.join("stale-run");
        std::fs::create_dir_all(&stale).unwrap();
        let long_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 10_000_000;
        let lease = serde_json::json!({
            "version": 1,
            "pid": 0,
            "host": "test-host",
            "start_unix": long_ago,
            "heartbeat_unix": long_ago,
            "purpose": "build",
            "state": "running",
            "cap_bytes": 0,
        });
        std::fs::write(
            stale.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let handles: Vec<_> = (0..6)
            .map(|_| {
                let r = root.clone();
                std::thread::spawn(move || {
                    execute_reap_command(&r, "normal", Some(0), None, Some("cmd-race"))
                })
            })
            .collect();
        let exits: Vec<i32> = handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect();
        assert!(
            exits.iter().all(|e| *e == exits[0]),
            "every caller reports the one recorded outcome: {exits:?}"
        );

        let status = ScratchStatus::load(&root).expect("status stays parseable after the race");
        let last = status.last_command.unwrap();
        assert_eq!(last.id, "cmd-race");
        assert!(
            last.detail.contains("1 dead leases"),
            "the recorded result is the run that swept, not a later no-op: {}",
            last.detail
        );
    }

    #[test]
    fn a_bad_level_or_command_id_is_an_error_not_a_refusal() {
        let guard = temp_root();
        let root = guard.path().to_path_buf();

        let level = execute_reap_command(&root, "bogus", Some(25), None, Some("cmd-ok"));
        assert!(level.is_err(), "an invalid level is a usage error");

        for bad in ["", "../escape", "a/b", ".hidden"] {
            let res = execute_reap_command(&root, "normal", Some(25), None, Some(bad));
            assert!(res.is_err(), "command id {bad:?} must be rejected");
        }
        assert!(
            !root.join(".status.json").exists(),
            "a rejected command writes nothing"
        );
    }

    #[test]
    fn a_manual_reap_without_an_id_still_persists_fresh_stats() {
        use zoder_core::scratch_status::ScratchStatus;

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let exit = execute_reap_command(&root, "normal", Some(0), None, None).unwrap();
        assert_eq!(exit, 0);
        let status = ScratchStatus::load(&root).unwrap();
        assert!(status.last_command.is_none());
        assert!(
            status.total_bytes > 0,
            "stats are persisted even with no command id"
        );
    }

    #[test]
    fn status_while_a_reap_command_runs_reports_but_never_rewrites_the_file() {
        use zoder_core::scratch_status::{lock_reap_command, LastCommand, ScratchStatus};

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let mut status = ScratchStatus::new(&root).unwrap();
        status.last_command = Some(LastCommand {
            id: "cmd-recorded".to_string(),
            at: 1000,
            level: "emergency".to_string(),
            freed_bytes: 7,
            status: "done".to_string(),
            detail: "seeded".to_string(),
        });
        status.save(&root).unwrap();
        let before = std::fs::read_to_string(root.join(".status.json")).unwrap();

        let held = lock_reap_command(&root).unwrap();
        let mut out = String::new();
        render_status(&root, true, &mut out).unwrap();
        assert!(
            out.contains("cmd-recorded"),
            "the report still shows the last command"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".status.json")).unwrap(),
            before,
            "a status read must not rewrite the file while a command holds the lock"
        );

        drop(held);
        let mut out = String::new();
        render_status(&root, true, &mut out).unwrap();
        let reloaded = ScratchStatus::load(&root).unwrap();
        assert_eq!(reloaded.last_command.unwrap().id, "cmd-recorded");
        assert!(
            reloaded.total_bytes > 0,
            "with no command running the refreshed stats are persisted"
        );
    }

    #[test]
    fn a_replay_reports_the_original_level() {
        use zoder_core::scratch_status::{LastCommand, ScratchStatus};

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let mut status = ScratchStatus::new(&root).unwrap();
        status.last_command = Some(LastCommand {
            id: "cmd-lvl".to_string(),
            at: 1000,
            level: "emergency".to_string(),
            freed_bytes: 0,
            status: "done".to_string(),
            detail: "seeded".to_string(),
        });
        status.save(&root).unwrap();
        let exit = execute_reap_command(&root, "normal", Some(25), None, Some("cmd-lvl")).unwrap();
        assert_eq!(exit, 0);
        assert!(
            !root.join(".refuse-new").exists(),
            "a replay never re-runs the refuse-new lifecycle"
        );
    }

    #[test]
    fn unknown_free_space_is_labelled_unknown_not_zero() {
        assert_eq!(free_pct_label(None), "unknown");
        assert_eq!(free_pct_label(Some(0)), "0%");
        assert_eq!(free_pct_label(Some(37)), "37%");
    }

    #[test]
    fn refuse_new_follows_the_level_and_ignores_unknown_free_space() {
        use RefuseNew::{Create, Keep, Remove};
        // emergency: below target creates, recovered removes
        assert_eq!(refuse_new_action("emergency", Some(10), 25, false), Create);
        assert_eq!(refuse_new_action("emergency", Some(10), 25, true), Keep);
        assert_eq!(refuse_new_action("emergency", Some(40), 25, true), Remove);
        assert_eq!(refuse_new_action("emergency", Some(40), 25, false), Keep);
        // other levels NEVER create or remove `.refuse-new`: it is an
        // emergency-only mechanism, so a normal/preemptive reap must not
        // lift a block a previous emergency command placed.
        assert_eq!(refuse_new_action("normal", Some(10), 25, false), Keep);
        assert_eq!(refuse_new_action("normal", Some(10), 25, true), Keep);
        assert_eq!(refuse_new_action("normal", Some(40), 25, true), Keep);
        assert_eq!(refuse_new_action("preemptive", Some(10), 25, false), Keep);
        assert_eq!(refuse_new_action("preemptive", Some(40), 25, true), Keep);
        // unknown free space changes nothing at any level
        for level in ["normal", "preemptive", "emergency"] {
            for exists in [false, true] {
                assert_eq!(refuse_new_action(level, None, 25, exists), Keep);
            }
        }
    }

    #[test]
    fn already_honored_done_retry_exits_zero() {
        use zoder_core::scratch_status::{LastCommand, ScratchStatus};

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let mut status = ScratchStatus::new(&root).unwrap();
        status.last_command = Some(LastCommand {
            id: "cmd-done".to_string(),
            at: 1000,
            level: "normal".to_string(),
            freed_bytes: 0,
            status: "done".to_string(),
            detail: "seeded".to_string(),
        });
        status.save(&root).unwrap();

        let exit = execute_reap_command(&root, "normal", Some(25), None, Some("cmd-done")).unwrap();
        assert_eq!(exit, 0, "a retried done command must exit 0");
    }

    #[test]
    fn preemptive_disposes_aged_terminal_trash_but_not_live_or_untimed() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let two_hours = 7200;
        let old_ts = now - (two_hours + 600);

        // A live non-dot dir whose loose lease claims `done`: must be left
        // untouched (finished runs never live as live directories).
        write_lease(&root.join("live-done"), "build", 1, "done");

        // Aged terminal entries in `.trash` with a real timestamp: disposed.
        write_trash_entry(&root, "old-done", "done", Some(old_ts));
        write_trash_entry(&root, "old-failed", "failed", Some(old_ts));

        // Missing timestamp: age unknown, never disposed.
        write_trash_entry(&root, "no-ts", "done", None);

        // Fresh terminal entry: younger than the threshold, kept.
        write_trash_entry(&root, "fresh-done", "done", Some(now));

        let _ = execute_reap_command(&root, "preemptive", Some(25), Some(two_hours), None).unwrap();

        assert!(
            !root.join(".trash/old-done").exists(),
            "aged done trash entry must be disposed"
        );
        assert!(
            !root.join(".trash/old-failed").exists(),
            "aged failed trash entry must be disposed"
        );
        assert!(
            root.join(".trash/no-ts").exists(),
            "an entry without a timestamp must not be treated as epoch"
        );
        assert!(
            root.join(".trash/fresh-done").exists(),
            "a fresh trash entry must be kept"
        );
        assert!(
            root.join("live-done").exists(),
            "a live directory must never be disposed by the extra pass"
        );
    }

    #[test]
    fn a_non_emergency_reap_never_removes_the_refuse_new_marker() {
        // `.refuse-new` is an emergency-only mechanism: a normal or
        // preemptive reap must leave a marker placed by a previous emergency
        // command exactly as it is, even when free space has recovered.
        let guard = temp_root();
        let root = guard.path().to_path_buf();
        let marker = root.join(".refuse-new");
        fs::write(&marker, "Created at 1000\n").unwrap();

        // A normal reap with plenty of free space: the marker must survive.
        let exit = execute_reap_command(&root, "normal", Some(0), None, None).unwrap();
        assert_eq!(exit, 0);
        assert!(
            marker.exists(),
            "a normal reap must not remove .refuse-new (emergency-only marker)"
        );

        // A preemptive reap: same, the marker must survive.
        let exit = execute_reap_command(&root, "preemptive", Some(0), None, None).unwrap();
        assert_eq!(exit, 0);
        assert!(
            marker.exists(),
            "a preemptive reap must not remove .refuse-new (emergency-only marker)"
        );

        // An emergency reap with recovered free space DOES remove it.
        let exit = execute_reap_command(&root, "emergency", Some(0), None, None).unwrap();
        assert_eq!(exit, 0);
        assert!(
            !marker.exists(),
            "an emergency reap removes .refuse-new once space recovers"
        );
    }

    #[test]
    fn sweep_records_last_command_despite_unreadable_sibling_lease() {
        use zoder_core::scratch_status::ScratchStatus;

        let guard = temp_root();
        let root = guard.path().to_path_buf();

        // A sibling live dir with a corrupt lease: collect_runs must skip it
        // instead of failing the whole status update.
        let bad = root.join("bad-sibling");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(".zoder-scratch.json"), "{ not json").unwrap();

        let exit =
            execute_reap_command(&root, "normal", Some(0), None, Some("cmd-corrupt")).unwrap();
        // Nothing to reap and free >= 0%: done.
        assert_eq!(exit, 0);

        // The command was recorded even though the sibling lease is broken,
        // so a retry is recognized as already honored.
        let reloaded = ScratchStatus::load(&root).unwrap();
        let last = reloaded.last_command.expect("last_command must be saved");
        assert_eq!(last.id, "cmd-corrupt");
    }

    #[test]
    fn exit_code_for_status_maps_all_statuses() {
        assert_eq!(exit_code_for_status("done"), 0);
        assert_eq!(exit_code_for_status("partial"), 3);
        assert_eq!(exit_code_for_status("refused"), 4);
        // An unknown/corrupt status is NOT a protocol refusal (4): it is a
        // data problem, reported as a generic error (1).
        assert_eq!(exit_code_for_status("anything-else"), 1);
        assert_eq!(exit_code_for_status(""), 1);
    }
}
