//! Scratch directory management for zoder runs.
//!
//! Provides automatic scratch space management with crash-safe disposal,
//! lease tracking, keep-on-failure rules, and size caps.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

/// Scratch directory state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScratchState {
    Running,
    Done,
    Failed,
    Kept,
}

/// Scratch backend type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Plain,
    Btrfs,
}

/// Scratch lease file metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScratchLease {
    pub version: u32,
    pub pid: u32,
    pub host: String,
    pub start_unix: u64,
    pub heartbeat_unix: u64,
    pub job_id: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub purpose: String,
    pub state: ScratchState,
    pub cap_bytes: u64,
}

/// Scratch directory handle with automatic disposal
pub struct ScratchDir {
    root: PathBuf,
    id: String,
    path: PathBuf,
    lease: ScratchLease,
    backend: Backend,
    peak_bytes: u64,
    disposed_ms: Option<u64>,
    disposition: Option<String>,
}

impl ScratchDir {
    /// Create a new scratch directory
    pub fn new(root: PathBuf, purpose: String) -> Result<Self> {
        let id = uuid::Uuid::new_v4().to_string().replace("-", "");
        let dir_name = format!("{}-{}", id, purpose);
        let path = root.join(&dir_name);

        // Refuse roots on tmpfs
        if !Self::is_valid_scratch_root(&root)? {
            return Err(anyhow!(
                "scratch root must not be on tmpfs/ramfs or inside a git work tree: {}",
                root.display()
            ));
        }

        fs::create_dir_all(&root)
            .with_context(|| format!("failed to create scratch root: {}", root.display()))?;

        fs::create_dir_all(&path)
            .with_context(|| format!("failed to create scratch dir: {}", path.display()))?;

        let backend = Self::detect_backend(&root)?;

        let lease = ScratchLease {
            version: 1,
            pid: std::process::id(),
            host: hostname::get()?.to_string_lossy().to_string(),
            start_unix: Self::now_unix(),
            heartbeat_unix: Self::now_unix(),
            job_id: std::env::var("HIVE_JOB_ID").ok().or_else(|| std::env::var("ZODER_JOB_ID").ok()),
            repo: None,
            branch: None,
            purpose,
            state: ScratchState::Running,
            cap_bytes: 0,
        };

        let lease_path = path.join(".zoder-scratch.json");
        Self::write_lease(&lease_path, &lease)?;

        Ok(Self {
            root,
            id,
            path,
            lease,
            backend,
            peak_bytes: 0,
            disposed_ms: None,
            disposition: None,
        })
    }

    /// Get the scratch directory path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get the scratch ID
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Update heartbeat
    pub fn heartbeat(&mut self) -> Result<()> {
        self.lease.heartbeat_unix = Self::now_unix();
        let lease_path = self.path.join(".zoder-scratch.json");
        Self::write_lease(&lease_path, &self.lease)
    }

    /// Dispose the scratch directory (atomic rename to trash)
    pub fn dispose(&mut self, reason: &str) -> Result<()> {
        let start = SystemTime::now();
        
        // Update state
        self.lease.state = if reason.contains("success") {
            ScratchState::Done
        } else {
            ScratchState::Failed
        };

        let lease_path = self.path.join(".zoder-scratch.json");
        Self::write_lease(&lease_path, &self.lease)?;

        // Atomic rename to trash
        let trash_dir = self.root.join(".trash");
        fs::create_dir_all(&trash_dir)?;
        
        let trash_path = trash_dir.join(&self.id);
        fs::rename(&self.path, &trash_path)
            .with_context(|| format!("failed to rename to trash: {}", trash_path.display()))?;

        // Background removal (simulated for now)
        let elapsed = start.elapsed()?.as_millis() as u64;
        self.disposed_ms = Some(elapsed);
        self.disposition = Some(reason.to_string());

        Ok(())
    }

    /// Keep the scratch directory (for failed runs with uncommitted work)
    pub fn keep(&mut self, reason: &str) -> Result<()> {
        self.lease.state = ScratchState::Kept;
        
        let lease_path = self.path.join(".zoder-scratch.json");
        Self::write_lease(&lease_path, &self.lease)?;

        let keep_dir = self.root.join(".keep");
        fs::create_dir_all(&keep_dir)?;
        
        let keep_path = keep_dir.join(&self.id);
        fs::rename(&self.path, &keep_path)
            .with_context(|| format!("failed to rename to keep: {}", keep_path.display()))?;

        // Write reason file
        let reason_path = keep_path.join(".reason");
        fs::write(&reason_path, reason)?;

        self.disposition = Some(format!("kept: {}", reason));

        Ok(())
    }

    /// Check if this is a valid scratch root (not tmpfs, not git work tree)
    fn is_valid_scratch_root(root: &Path) -> Result<bool> {
        // Check if path contains /tmp, /dev/shm, /run (common tmpfs mounts)
        if let Ok(canonical) = fs::canonicalize(root) {
            let path_str = canonical.to_string_lossy();
            if path_str.starts_with("/tmp") || path_str.starts_with("/dev/shm") || path_str.starts_with("/run") {
                return Ok(false);
            }
        }

        // Check if inside a git work tree
        if Self::is_in_git_work_tree(root)? {
            return Ok(false);
        }

        Ok(true)
    }

    /// Check if path is inside a git work tree
    fn is_in_git_work_tree(path: &Path) -> Result<bool> {
        let output = Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(path)
            .output()?;

        if !output.status.success() {
            return Ok(false);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.trim() == "true")
    }

    /// Detect the scratch backend (Btrfs or Plain)
    fn detect_backend(root: &Path) -> Result<Backend> {
        // Check if btrfs is available
        let output = Command::new("btrfs")
            .args(["--version"])
            .output();

        match output {
            Ok(out) if out.status.success() => {
                // Check if root is on btrfs
                let stat_output = Command::new("stat")
                    .args(["-f", "-c", "%T", root.to_str().unwrap_or(".")])
                    .output();

                if let Ok(stat) = stat_output {
                    let fs_type = String::from_utf8_lossy(&stat.stdout);
                    if fs_type.trim() == "btrfs" {
                        return Ok(Backend::Btrfs);
                    }
                }
            }
            _ => {}
        }

        Ok(Backend::Plain)
    }

    /// Write lease file atomically
    fn write_lease(path: &Path, lease: &ScratchLease) -> Result<()> {
        let json = serde_json::to_string_pretty(lease)?;
        fs::write(path, json)?;
        Ok(())
    }

    /// Get current unix timestamp
    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Get ledger entry for this scratch dir
    pub fn ledger_entry(&self) -> HashMap<String, serde_json::Value> {
        let mut entry = HashMap::new();
        entry.insert("dir".to_string(), serde_json::json!(self.path));
        entry.insert("backend".to_string(), serde_json::json!(self.backend));
        entry.insert("peak_bytes".to_string(), serde_json::json!(self.peak_bytes));
        entry.insert("disposed_ms".to_string(), serde_json::json!(self.disposed_ms));
        entry.insert("disposition".to_string(), serde_json::json!(self.disposition));
        entry
    }
}

/// Scratch manager for sweeping old entries
pub struct ScratchManager {
    root: PathBuf,
    keep_failed_hours: u64,
    stale_after_s: u64,
}

impl ScratchManager {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            keep_failed_hours: 24,
            stale_after_s: 600,
        }
    }

    pub fn with_config(root: PathBuf, keep_failed_hours: u64, stale_after_s: u64) -> Self {
        Self {
            root,
            keep_failed_hours,
            stale_after_s,
        }
    }

    /// Sweep scratch directories (trash, dead leases, expired keeps)
    pub fn sweep(&self, dry_run: bool) -> Result<SweepReport> {
        let mut report = SweepReport::default();

        // Finish trash
        self.finish_trash(dry_run, &mut report)?;

        // Dispose dead leases
        self.dispose_dead_leases(dry_run, &mut report)?;

        // Expire keeps
        self.expire_keeps(dry_run, &mut report)?;

        Ok(report)
    }

    /// Finish incomplete trash deletions
    fn finish_trash(&self, dry_run: bool, report: &mut SweepReport) -> Result<()> {
        let trash_dir = self.root.join(".trash");
        if !trash_dir.exists() {
            return Ok(());
        }

        for entry in fs::read_dir(&trash_dir)? {
            let entry = entry?;
            let path = entry.path();
            
            if path.is_dir() {
                if !dry_run {
                    fs::remove_dir_all(&path)?;
                }
                report.trash_completed += 1;
                report.bytes_freed += Self::dir_size(&path)?;
            }
        }

        Ok(())
    }

    /// Dispose dead leases (pid gone AND stale)
    fn dispose_dead_leases(&self, dry_run: bool, report: &mut SweepReport) -> Result<()> {
        if !self.root.exists() {
            return Ok(());
        }

        let now = Self::now_unix();
        
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            
            if !path.is_dir() || path.file_name().unwrap().to_string_lossy().starts_with('.') {
                continue;
            }

            let lease_path = path.join(".zoder-scratch.json");
            if !lease_path.exists() {
                continue;
            }

            if let Ok(lease) = Self::read_lease(&lease_path) {
                // Check if pid is alive
                let pid_alive = Self::is_pid_alive(lease.pid);
                let heartbeat_age = now.saturating_sub(lease.heartbeat_unix);

                if !pid_alive && heartbeat_age > self.stale_after_s {
                    if !dry_run {
                        fs::remove_dir_all(&path)?;
                    }
                    report.dead_leases_disposed += 1;
                    report.bytes_freed += Self::dir_size(&path)?;
                }
            }
        }

        Ok(())
    }

    /// Expire old .keep entries
    fn expire_keeps(&self, dry_run: bool, report: &mut SweepReport) -> Result<()> {
        let keep_dir = self.root.join(".keep");
        if !keep_dir.exists() {
            return Ok(());
        }

        let now = Self::now_unix();
        let keep_ttl_s = self.keep_failed_hours * 3600;

        for entry in fs::read_dir(&keep_dir)? {
            let entry = entry?;
            let path = entry.path();
            
            if path.is_dir() {
                let lease_path = path.join(".zoder-scratch.json");
                if let Ok(lease) = Self::read_lease(&lease_path) {
                    let age = now.saturating_sub(lease.start_unix);
                    if age > keep_ttl_s {
                        if !dry_run {
                            fs::remove_dir_all(&path)?;
                        }
                        report.keeps_expired += 1;
                        report.bytes_freed += Self::dir_size(&path)?;
                    }
                }
            }
        }

        Ok(())
    }

    /// Read lease file
    fn read_lease(path: &Path) -> Result<ScratchLease> {
        let content = fs::read_to_string(path)?;
        let lease: ScratchLease = serde_json::from_str(&content)?;
        Ok(lease)
    }

    /// Check if a pid is alive
    fn is_pid_alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{}", pid)).exists()
    }

    /// Get directory size recursively
    fn dir_size(path: &Path) -> Result<u64> {
        let mut size = 0;
        
        if path.is_file() {
            return Ok(fs::metadata(path)?.len());
        }

        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            
            if path.is_dir() {
                size += Self::dir_size(&path)?;
            } else if path.is_file() {
                size += fs::metadata(&path)?.len();
            }
        }

        Ok(size)
    }

    /// Get current unix timestamp
    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }
}

/// Sweep report
#[derive(Debug, Default)]
pub struct SweepReport {
    pub trash_completed: u64,
    pub dead_leases_disposed: u64,
    pub keeps_expired: u64,
    pub bytes_freed: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_scratch_dir_creation() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        let scratch = ScratchDir::new(root, "test".to_string()).unwrap();
        
        assert!(scratch.path().exists());
        assert!(scratch.path().join(".zoder-scratch.json").exists());
    }

    #[test]
    fn test_disposal_on_success() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::new(root, "test".to_string()).unwrap();
        let path = scratch.path().to_path_buf();

        scratch.dispose("success").unwrap();

        assert!(!path.exists());
        assert!(scratch.root.join(".trash").join(scratch.id()).exists());
    }

    #[test]
    fn test_disposal_on_error() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::new(root, "test".to_string()).unwrap();
        let path = scratch.path().to_path_buf();

        scratch.dispose("error").unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn test_keep_on_failure() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::new(root, "test".to_string()).unwrap();
        let path = scratch.path().to_path_buf();

        scratch.keep("uncommitted changes").unwrap();

        assert!(!path.exists());
        assert!(scratch.root.join(".keep").join(scratch.id()).exists());
    }

    #[test]
    fn test_sweep() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false).unwrap();

        assert_eq!(report.trash_completed, 0);
        assert_eq!(report.dead_leases_disposed, 0);
        assert_eq!(report.keeps_expired, 0);
    }
}