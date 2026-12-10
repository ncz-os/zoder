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
                    ScratchManager::from_scratch_config_with_root(&scratch_cfg, explicit)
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

/// List scratch directories
fn list_scratch_dirs(root: &PathBuf, json: bool) -> Result<()> {
    if !root.exists() {
        if json {
            println!("[]");
        } else {
            println!("No scratch directories found");
        }
        return Ok(());
    }

    let mut entries = Vec::new();

    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            if let Some(file_name) = path.file_name() {
                if file_name.to_string_lossy().starts_with('.') {
                    continue;
                }
            }

            let lease_path = path.join(".zoder-scratch.json");
            if lease_path.exists() {
                let content = std::fs::read_to_string(&lease_path)?;
                let lease: serde_json::Value = serde_json::from_str(&content)
                    .with_context(|| format!("failed to parse lease in {}", path.display()))?;

                if json {
                    entries.push(serde_json::json!({
                        "path": path,
                        "lease": lease
                    }));
                } else {
                    let purpose = lease
                        .get("purpose")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let pid = lease.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);

                    if let Some(file_name) = path.file_name() {
                        println!("{}: {} (pid {})", file_name.to_string_lossy(), purpose, pid);
                    }
                }
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if entries.is_empty() {
        println!("No scratch directories found");
    }

    Ok(())
}

/// Show usage statistics
fn show_usage(root: &PathBuf) -> Result<()> {
    if !root.exists() {
        println!("No scratch root at {}", root.display());
        return Ok(());
    }

    let total_size = calculate_dir_size(root)?;

    println!("Scratch usage:");
    println!("  Root: {}", root.display());
    println!(
        "  Total size: {} bytes ({} MiB)",
        total_size,
        total_size as f64 / 1_048_576.0
    );

    // Count by state
    let mut running = 0;
    let mut done = 0;
    let mut failed = 0;
    let mut kept = 0;

    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            if let Some(file_name) = path.file_name() {
                if file_name.to_string_lossy().starts_with('.') {
                    continue;
                }
            }

            let lease_path = path.join(".zoder-scratch.json");
            if lease_path.exists() {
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
        }
    }

    println!("\nBy state:");
    println!("  Running: {}", running);
    println!("  Done: {}", done);
    println!("  Failed: {}", failed);
    println!("  Kept: {}", kept);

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
