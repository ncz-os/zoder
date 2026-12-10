//! Scratch management CLI commands.

use anyhow::{Context, Result};
use clap::Subcommand;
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
        /// Only reap directories with a dead lease (pid gone AND heartbeat
        /// stale). Skips trash completion and keep expiration. Useful for
        /// reapers that want to clean up crashed runs without touching
        /// completed or kept directories.
        #[arg(long)]
        leases_only: bool,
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
