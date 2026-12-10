//! Scratch management CLI commands.

use anyhow::{Context, Result};
use clap::Subcommand;
use std::fs;
use std::path::PathBuf;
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

/// Execute a scratch CLI command
pub async fn run_scratch_command(command: ScratchCommand) -> Result<()> {
    match command {
        ScratchCommand::Ls { json } => {
            let root = get_scratch_root()?;
            list_scratch_dirs(&root, json)?;
        }
        ScratchCommand::Usage => {
            let root = get_scratch_root()?;
            show_usage(&root)?;
        }
        ScratchCommand::Reap {
            dry_run,
            older_than,
            root,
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
            let report = manager.sweep(dry_run, older_than_secs)?;

            println!("Sweep complete:");
            println!("  Trash completed: {}", report.trash_completed);
            println!("  Dead leases disposed: {}", report.dead_leases_disposed);
            println!("  Keeps expired: {}", report.keeps_expired);
            println!("  Bytes freed: {}", report.bytes_freed);
        }
        ScratchCommand::Status { json } => {
            let root = get_scratch_root()?;
            show_status(&root, json)?;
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

            let exit_code = execute_reap_command(
                &root,
                &level,
                target_free_pct,
                older_than_secs,
                command_id.as_deref(),
            )?;

            std::process::exit(exit_code);
        }
    }

    Ok(())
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
fn show_status(root: &PathBuf, json: bool) -> Result<()> {
    let mut out = String::new();
    render_status(root, json, &mut out)?;
    print!("{out}");
    Ok(())
}

/// Render the `status` report into `out` (no printing), so the command and
/// its tests share one formatter.
fn render_status(root: &PathBuf, json: bool, out: &mut String) -> Result<()> {
    use zoder_core::scratch_status::ScratchStatus;

    // Try to load existing status, or compute new one
    let status = if root.join(".status.json").exists() {
        ScratchStatus::load(root)?
    } else {
        let mut status = ScratchStatus::new(root)?;
        status.update(root)?;
        status
    };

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
        out.push_str(&format!("\nStorage breakdown:\n"));
        out.push_str(&format!("  Run bytes: {}\n", status.run_bytes));
        out.push_str(&format!("  Trash bytes: {}\n", status.trash_bytes));
        out.push_str(&format!("  Keep bytes: {}\n", status.keep_bytes));

        if let Some(ref cmd) = status.last_command {
            out.push_str(&format!("\nLast command:\n"));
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
    root: &PathBuf,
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

    // Validate level
    if level != "normal" && level != "preemptive" && level != "emergency" {
        eprintln!(
            "Invalid level: {} (expected normal, preemptive, or emergency)",
            level
        );
        return Ok(4);
    }

    // Load or create status
    let mut status = if root.join(".status.json").exists() {
        ScratchStatus::load(root)?
    } else {
        ScratchStatus::new(root)?
    };

    // Check for command idempotence: if command_id was already honored, skip
    if let Some(cmd_id) = command_id {
        if let Some(ref last_cmd) = status.last_command {
            if last_cmd.id == cmd_id {
                // Command already executed; report success without re-executing
                eprintln!("Command {} already honored, skipping", cmd_id);
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "command_id": cmd_id,
                        "level": level,
                        "freed_bytes": last_cmd.freed_bytes,
                        "status": last_cmd.status,
                        "already_honored": true,
                        "current_free_pct": 0,
                        "target_free_pct": target_free_pct.unwrap_or(25),
                    }))?
                );
                return Ok(0);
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

    let manager = ScratchManager::from_scratch_config_with_root(&scratch_cfg, root.clone())?;
    let report = manager.sweep(false, older_than_secs)?;

    // For preemptive and emergency: dispose finished (done/failed) runs older than older_than_s
    // If older_than_secs is None, use a default threshold (2 hours) for preemptive/emergency
    let mut extra_freed = 0u64;
    let mut finished_runs_disposed = 0u64;

    if level == "preemptive" || level == "emergency" {
        // Use the provided older_than_secs, or default to 2 hours (7200 seconds)
        let min_age = older_than_secs.unwrap_or(7200);
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Scan root for done/failed run directories
        if root.exists() {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let path = entry.path();

                // Skip symlinks, dot dirs, and non-directories
                if path.is_symlink() || !path.is_dir() {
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

                // Read lease to check state and age
                if let Ok(content) = fs::read_to_string(&lease_path) {
                    if let Ok(lease) = serde_json::from_str::<serde_json::Value>(&content) {
                        let state = lease.get("state").and_then(|v| v.as_str()).unwrap_or("");
                        let start_unix = lease
                            .get("start_unix")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let age = now_ts.saturating_sub(start_unix);

                        // Only dispose done/failed runs older than min_age
                        if (state == "done" || state == "failed") && age >= min_age {
                            // Measure size BEFORE deletion
                            let size = ScratchManager::dir_size_public(&path)
                                .unwrap_or(0);

                            // Delete the directory
                            if fs::remove_dir_all(&path).is_ok() {
                                extra_freed = extra_freed.saturating_add(size);
                                finished_runs_disposed += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    // After sweep, refresh stats and manage refuse-new lifecycle
    status.update(root)?;

    let total_freed = report.bytes_freed.saturating_add(extra_freed);
    let current_free_pct = if status.total_bytes > 0 {
        ((status.free_bytes as f64 / status.total_bytes as f64) * 100.0) as u32
    } else {
        0
    };

    // Manage refuse-new based on emergency state and current free space
    // Emergency mode: create refuse-new if below target, remove if recovered
    // Non-emergency: remove refuse-new if it exists and space has recovered
    if level == "emergency" {
        if current_free_pct < target_pct {
            if !refuse_new_path.exists() {
                fs::write(&refuse_new_path, format!("Created at {}\n", now))?;
            }
        } else if refuse_new_path.exists() {
            fs::remove_file(&refuse_new_path)?;
        }
    } else {
        // Non-emergency: remove refuse-new if space has recovered
        if refuse_new_path.exists() && current_free_pct >= target_pct {
            fs::remove_file(&refuse_new_path)?;
        }
    }

    // Determine command status based on whether goals were met
    let cmd_status = if total_freed > 0 && current_free_pct >= target_pct {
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
                "Sweep: {} trash, {} dead leases, {} keeps expired, {} finished runs disposed. Free: {:.1}% (target {}%)",
                report.trash_completed,
                report.dead_leases_disposed,
                report.keeps_expired,
                finished_runs_disposed,
                current_free_pct as f64,
                target_pct
            ),
        });

        status.save(root)?;
    }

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
        "current_free_pct": current_free_pct,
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
    let exit_code = match cmd_status {
        "done" => 0,
        "partial" => 3,
        _ => 4,
    };

    Ok(exit_code)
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
}
