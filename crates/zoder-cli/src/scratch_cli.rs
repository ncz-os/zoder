//! Scratch management CLI commands.

use std::path::PathBuf;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use zoder_core::scratch::ScratchManager;

#[derive(Parser)]
pub struct ScratchArgs {
    #[command(subcommand)]
    pub command: ScratchCommand,
}

#[derive(Subcommand)]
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
pub async fn run_scratch_command(args: ScratchArgs) -> Result<()> {
    match args.command {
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
            let root = match root {
                Some(p) => p,
                None => get_scratch_root().context("failed to resolve scratch root")?,
            };

            let manager = ScratchManager::new(root);
            let report = manager.sweep(dry_run)?;

            println!("Sweep complete:");
            println!("  Trash completed: {}", report.trash_completed);
            println!("  Dead leases disposed: {}", report.dead_leases_disposed);
            println!("  Keeps expired: {}", report.keeps_expired);
            println!("  Bytes freed: {}", report.bytes_freed);

            if let Some(ref older) = older_than {
                println!("  (note: --older-than {} is not yet implemented)", older);
            }
        }
    }

    Ok(())
}

/// Get the scratch root directory
fn get_scratch_root() -> Result<PathBuf> {
    if let Ok(root) = std::env::var("ZODER_SCRATCH_ROOT") {
        return Ok(PathBuf::from(root));
    }

    // Use zoder_core's config home lookup
    let home = zoder_core::config::Config::home();
    Ok(home.join("scratch"))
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

        if path.is_dir() && !path.file_name().unwrap().to_string_lossy().starts_with('.') {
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
                    println!("{}: {} (pid {})", path.file_name().unwrap().to_string_lossy(), purpose, pid);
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

        if path.is_dir() && !path.file_name().unwrap().to_string_lossy().starts_with('.') {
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
            return Ok(0); // Skip deep recursion
        }

        let mut size = 0;

        if path.is_file() {
            return Ok(std::fs::metadata(path)?.len());
        }

        if path.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();

                // Skip symlinks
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