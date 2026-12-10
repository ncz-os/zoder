//! Scratch status file management and command watcher.
//!
//! This module implements the zoder <-> Hive scratch channel:
//! - Status file (.status.json) tracks volume, runs, and last operations
//! - Command watcher reads instructions from .commands/ directory
//! - Refuse-new file lifecycle for emergency mode

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::scratch::{ScratchLease, ScratchState};

/// Current unix timestamp
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// One run entry in the status file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusRun {
    pub job_id: Option<String>,
    pub purpose: String,
    pub bytes: u64,
    pub state: String,
    pub age_s: u64,
}

/// Last sweep operation summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastSweep {
    pub at: u64,
    pub freed_bytes: u64,
    pub reaped: u64,
    pub budget_exhausted: bool,
}

/// Last command execution result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastCommand {
    pub id: String,
    pub at: u64,
    pub level: String,
    pub freed_bytes: u64,
    pub status: String,
    pub detail: String,
}

/// Scratch directory status file (protocol v1)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScratchStatus {
    pub v: u32,
    pub updated_at: u64,
    pub root: String,
    pub fs: String,
    pub backend: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_pct: f64,
    pub inodes_used_pct: f64,
    pub runs: Vec<StatusRun>,
    pub run_bytes: u64,
    pub trash_bytes: u64,
    pub keep_bytes: u64,
    pub last_sweep: LastSweep,
    pub last_command: Option<LastCommand>,
}

impl ScratchStatus {
    /// Create a new empty status
    pub fn new(root: &Path) -> Result<Self> {
        Ok(Self {
            v: 1,
            updated_at: now_unix(),
            root: root.display().to_string(),
            fs: "unknown".to_string(),
            backend: "plain".to_string(),
            total_bytes: 0,
            free_bytes: 0,
            used_pct: 0.0,
            inodes_used_pct: 0.0,
            runs: Vec::new(),
            run_bytes: 0,
            trash_bytes: 0,
            keep_bytes: 0,
            last_sweep: LastSweep {
                at: 0,
                freed_bytes: 0,
                reaped: 0,
                budget_exhausted: false,
            },
            last_command: None,
        })
    }

    /// Load status from file, or create new if missing
    pub fn load(root: &Path) -> Result<Self> {
        let status_path = root.join(".status.json");
        if status_path.exists() {
            let content = fs::read_to_string(&status_path)
                .with_context(|| format!("failed to read {}", status_path.display()))?;
            let status: Self = serde_json::from_str(&content).with_context(|| {
                format!("failed to parse status file: {}", status_path.display())
            })?;
            Ok(status)
        } else {
            Self::new(root)
        }
    }

    /// Write status file atomically
    pub fn save(&self, root: &Path) -> Result<()> {
        let status_path = root.join(".status.json");
        let temp_path = root.join(format!(".status.json.tmp{}", std::process::id()));

        let json = serde_json::to_string_pretty(self)?;
        fs::write(&temp_path, &json)
            .with_context(|| format!("failed to write temp status: {}", temp_path.display()))?;

        fs::rename(&temp_path, &status_path)
            .with_context(|| format!("failed to rename status file: {}", status_path.display()))?;

        Ok(())
    }

    /// Compute filesystem statistics using statvfs
    pub fn compute_filesystem_stats(&mut self, root: &Path) -> Result<()> {
        use std::mem;

        #[repr(C)]
        struct StatVfs {
            f_bsize: u64,
            f_frsize: u64,
            f_blocks: u64,
            f_bfree: u64,
            f_bavail: u64,
            f_files: u64,
            f_ffree: u64,
            f_favail: u64,
            f_fsid: u64,
            f_flag: u64,
            f_namemax: u64,
        }

        extern "C" {
            fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> i32;
        }

        let c_path = std::ffi::CString::new(root.display().to_string())?;
        let mut buf: StatVfs = unsafe { mem::zeroed() };

        let rc = unsafe { statvfs(c_path.as_ptr(), &mut buf) };
        if rc != 0 {
            return Err(anyhow::anyhow!(
                "statvfs failed for {}: {}",
                root.display(),
                std::io::Error::last_os_error()
            ));
        }

        let total = buf.f_blocks * buf.f_frsize;
        let free = buf.f_bavail * buf.f_frsize;
        let used = total.saturating_sub(free);

        self.total_bytes = total;
        self.free_bytes = free;
        self.used_pct = if total > 0 {
            (used as f64 / total as f64) * 100.0
        } else {
            0.0
        };

        if buf.f_files > 0 {
            let inodes_used = buf.f_files.saturating_sub(buf.f_ffree);
            self.inodes_used_pct = (inodes_used as f64 / buf.f_files as f64) * 100.0;
        }

        Ok(())
    }

    /// Detect filesystem type
    pub fn detect_filesystem(&mut self, _root: &Path) -> Result<()> {
        // Use statfs magic number to detect filesystem
        // Note: statfs_magic is private in ScratchDir, so we'll use a simpler approach
        // For now, just mark as unknown - the filesystem detection can be improved later
        self.fs = "unknown".to_string();
        Ok(())
    }

    /// Collect run information from scratch directories
    pub fn collect_runs(&mut self, root: &Path) -> Result<()> {
        let mut runs = Vec::new();
        let now = now_unix();

        // Scan root for live directories
        if root.exists() {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let path = entry.path();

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

                let content = fs::read_to_string(&lease_path)?;
                let lease: ScratchLease = serde_json::from_str(&content)?;

                let bytes = Self::dir_size(&path)?;
                let age_s = now.saturating_sub(lease.start_unix);

                runs.push(StatusRun {
                    job_id: lease.job_id,
                    purpose: lease.purpose,
                    bytes,
                    state: match lease.state {
                        ScratchState::Running => "running".to_string(),
                        ScratchState::Done => "done".to_string(),
                        ScratchState::Failed => "failed".to_string(),
                        ScratchState::Kept => "kept".to_string(),
                    },
                    age_s,
                });
            }
        }

        // Sort by bytes descending, keep max 20
        runs.sort_by_key(|r| std::cmp::Reverse(r.bytes));
        runs.truncate(20);
        self.runs = runs;

        Ok(())
    }

    /// Calculate total bytes in run directories
    pub fn calculate_run_bytes(&mut self, root: &Path) -> Result<()> {
        let mut total = 0;

        if root.exists() {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let path = entry.path();

                if !path.is_dir() {
                    continue;
                }

                if let Some(file_name) = path.file_name() {
                    if file_name.to_string_lossy().starts_with('.') {
                        continue;
                    }
                }

                total += Self::dir_size(&path)?;
            }
        }

        self.run_bytes = total;
        Ok(())
    }

    /// Calculate trash bytes
    pub fn calculate_trash_bytes(&mut self, root: &Path) -> Result<()> {
        let trash_dir = root.join(".trash");
        if !trash_dir.exists() {
            self.trash_bytes = 0;
            return Ok(());
        }

        let mut total = 0;
        for entry in fs::read_dir(&trash_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                total += Self::dir_size(&path)?;
            }
        }

        self.trash_bytes = total;
        Ok(())
    }

    /// Calculate keep bytes
    pub fn calculate_keep_bytes(&mut self, root: &Path) -> Result<()> {
        let keep_dir = root.join(".keep");
        if !keep_dir.exists() {
            self.keep_bytes = 0;
            return Ok(());
        }

        let mut total = 0;
        for entry in fs::read_dir(&keep_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                total += Self::dir_size(&path)?;
            }
        }

        self.keep_bytes = total;
        Ok(())
    }

    /// Update all statistics and save
    pub fn update(&mut self, root: &Path) -> Result<()> {
        self.updated_at = now_unix();
        self.compute_filesystem_stats(root)?;
        self.detect_filesystem(root)?;
        self.collect_runs(root)?;
        self.calculate_run_bytes(root)?;
        self.calculate_trash_bytes(root)?;
        self.calculate_keep_bytes(root)?;
        self.save(root)
    }

    /// Get directory size recursively
    fn dir_size(path: &Path) -> Result<u64> {
        fn size_recursive(path: &Path, depth: u32) -> Result<u64> {
            if depth > 50 {
                return Ok(0);
            }

            let mut size = 0;

            if path.is_file() {
                return Ok(fs::metadata(path)?.len());
            }

            if path.is_dir() {
                for entry in fs::read_dir(path)? {
                    let entry = entry?;
                    let path = entry.path();

                    if path.is_symlink() {
                        continue;
                    }

                    if path.is_dir() {
                        size += size_recursive(&path, depth + 1)?;
                    } else if path.is_file() {
                        size += fs::metadata(&path)?.len();
                    }
                }
            }

            Ok(size)
        }

        size_recursive(path, 0)
    }
}

/// Command from Hive requesting scratch reaping
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScratchReapCommand {
    pub id: String,
    pub requested_at: u64,
    pub level: String,
    pub target_free_pct: u32,
    pub older_than_s: u64,
}

impl ScratchReapCommand {
    /// Load command from file
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read command file: {}", path.display()))?;
        let cmd: Self = serde_json::from_str(&content)
            .with_context(|| format!("failed to parse command: {}", path.display()))?;
        Ok(cmd)
    }

    /// Validate command id is safe (no path separators)
    pub fn validate(&self) -> Result<()> {
        if self.id.contains('/') || self.id.contains('\\') || self.id.contains("..") {
            return Err(anyhow::anyhow!(
                "invalid command id: {} (must be a single path segment)",
                self.id
            ));
        }
        Ok(())
    }
}

/// Command watcher for reading Hive instructions
pub struct CommandWatcher {
    #[allow(dead_code)]
    root: PathBuf,
    commands_dir: PathBuf,
    done_dir: PathBuf,
}

impl CommandWatcher {
    pub fn new(root: PathBuf) -> Self {
        let commands_dir = root.join(".commands");
        let done_dir = commands_dir.join("done");
        Self {
            root,
            commands_dir,
            done_dir,
        }
    }

    /// Ensure command directories exist
    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.commands_dir)?;
        fs::create_dir_all(&self.done_dir)?;
        Ok(())
    }

    /// Check for new commands (not already processed)
    pub fn check_new_commands(&self) -> Result<Vec<ScratchReapCommand>> {
        if !self.commands_dir.exists() {
            return Ok(Vec::new());
        }

        let mut commands = Vec::new();

        for entry in fs::read_dir(&self.commands_dir)? {
            let entry = entry?;
            let path = entry.path();

            // Skip done subdirectory and non-json files
            if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }

            // Parse command
            match ScratchReapCommand::load(&path) {
                Ok(cmd) => {
                    if let Err(e) = cmd.validate() {
                        eprintln!("Invalid command {:?}: {}", path, e);
                        continue;
                    }
                    commands.push(cmd);
                }
                Err(e) => {
                    eprintln!("Failed to load command {:?}: {}", path, e);
                    // Record as failed but don't crash
                }
            }
        }

        Ok(commands)
    }

    /// Mark command as done (move to done/)
    pub fn mark_done(&self, id: &str) -> Result<()> {
        let src = self.commands_dir.join(format!("{}.json", id));
        let dst = self.done_dir.join(format!("{}.json", id));

        if src.exists() {
            fs::rename(&src, &dst)?;

            // Keep only last 50 done commands
            let mut done_files: Vec<_> = fs::read_dir(&self.done_dir)?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_file())
                .collect();

            done_files.sort_by_key(|e| {
                e.metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| {
                        t.duration_since(std::time::SystemTime::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0)
                    })
                    .unwrap_or(0)
            });

            if done_files.len() > 50 {
                for old in done_files.iter().take(done_files.len() - 50) {
                    let _ = fs::remove_file(old.path());
                }
            }
        }

        Ok(())
    }

    /// Write command file (used by tests)
    pub fn write_command(&self, cmd: &ScratchReapCommand) -> Result<()> {
        self.ensure_dirs()?;
        let path = self.commands_dir.join(format!("{}.json", cmd.id));
        let json = serde_json::to_string_pretty(cmd)?;
        fs::write(&path, json)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Create a test root directory
    fn test_root() -> TempDir {
        let mut builder = tempfile::Builder::new();
        builder.prefix("zoder-scratch-status-test-");
        match std::env::var("TMPDIR").ok().filter(|s| !s.is_empty()) {
            Some(tmpdir) => builder.tempdir_in(tmpdir).expect("temp root under $TMPDIR"),
            None => builder.tempdir().expect("temp root"),
        }
    }

    #[test]
    fn test_status_creation_and_serialization() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let mut status = ScratchStatus::new(root).unwrap();
        status.updated_at = 1234567890;
        status.fs = "ext4".to_string();
        status.backend = "plain".to_string();
        status.total_bytes = 1000000;
        status.free_bytes = 500000;
        status.used_pct = 50.0;
        status.inodes_used_pct = 30.0;

        status.runs.push(StatusRun {
            job_id: Some("job1".to_string()),
            purpose: "test".to_string(),
            bytes: 1000,
            state: "running".to_string(),
            age_s: 3600,
        });

        status.run_bytes = 1000;
        status.trash_bytes = 500;
        status.keep_bytes = 200;

        status.last_sweep = LastSweep {
            at: 1234567000,
            freed_bytes: 1500,
            reaped: 3,
            budget_exhausted: false,
        };

        status.last_command = Some(LastCommand {
            id: "cmd1".to_string(),
            at: 1234567100,
            level: "normal".to_string(),
            freed_bytes: 1000,
            status: "done".to_string(),
            detail: "Test command".to_string(),
        });

        status.save(root).unwrap();

        let loaded = ScratchStatus::load(root).unwrap();
        assert_eq!(loaded.updated_at, 1234567890);
        assert_eq!(loaded.fs, "ext4");
        assert_eq!(loaded.runs.len(), 1);
        assert_eq!(loaded.runs[0].job_id, Some("job1".to_string()));
        assert!(loaded.last_command.is_some());
    }

    #[test]
    fn test_status_atomic_write() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let status = ScratchStatus::new(root).unwrap();

        // Write multiple times to ensure atomicity
        for i in 0..5 {
            let mut s = status.clone();
            s.updated_at = 1000 + i;
            s.save(root).unwrap();
        }

        // Verify final state is consistent
        let final_status = ScratchStatus::load(root).unwrap();
        assert_eq!(final_status.updated_at, 1004);
    }

    #[test]
    fn test_status_run_collection() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        // Create some scratch directories with leases
        fs::create_dir_all(root.join("run1-test")).unwrap();
        fs::write(
            root.join("run1-test/.zoder-scratch.json"),
            serde_json::to_string(&ScratchLease {
                version: 1,
                pid: 1234,
                host: "test".to_string(),
                start_unix: 1000,
                heartbeat_unix: 2000,
                kept_unix: None,
                job_id: Some("job1".to_string()),
                repo: None,
                branch: None,
                purpose: "test".to_string(),
                state: ScratchState::Running,
                cap_bytes: 0,
            })
            .unwrap(),
        )
        .unwrap();

        fs::write(root.join("run1-test/data.txt"), "test data").unwrap();

        let mut status = ScratchStatus::new(root).unwrap();
        status.collect_runs(root).unwrap();

        assert_eq!(status.runs.len(), 1);
        assert_eq!(status.runs[0].purpose, "test");
        assert_eq!(status.runs[0].state, "running");
    }

    #[test]
    fn test_command_validation() {
        let valid_cmd = ScratchReapCommand {
            id: "valid-id-123".to_string(),
            requested_at: 1000,
            level: "normal".to_string(),
            target_free_pct: 25,
            older_than_s: 7200,
        };
        assert!(valid_cmd.validate().is_ok());

        let invalid_cmd = ScratchReapCommand {
            id: "../escape".to_string(),
            requested_at: 1000,
            level: "normal".to_string(),
            target_free_pct: 25,
            older_than_s: 7200,
        };
        assert!(invalid_cmd.validate().is_err());

        let invalid_cmd2 = ScratchReapCommand {
            id: "path/separator".to_string(),
            requested_at: 1000,
            level: "normal".to_string(),
            target_free_pct: 25,
            older_than_s: 7200,
        };
        assert!(invalid_cmd2.validate().is_err());
    }

    #[test]
    fn test_command_watcher_write_and_read() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        let cmd = ScratchReapCommand {
            id: "test-cmd-1".to_string(),
            requested_at: 1000,
            level: "preemptive".to_string(),
            target_free_pct: 30,
            older_than_s: 3600,
        };

        watcher.write_command(&cmd).unwrap();

        let commands = watcher.check_new_commands().unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].id, "test-cmd-1");
        assert_eq!(commands[0].level, "preemptive");
    }

    #[test]
    fn test_command_watcher_mark_done() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        let cmd = ScratchReapCommand {
            id: "test-cmd-2".to_string(),
            requested_at: 1000,
            level: "normal".to_string(),
            target_free_pct: 25,
            older_than_s: 7200,
        };

        watcher.write_command(&cmd).unwrap();

        // Verify it's in commands dir
        let commands = watcher.check_new_commands().unwrap();
        assert_eq!(commands.len(), 1);

        // Mark as done
        watcher.mark_done("test-cmd-2").unwrap();

        // Verify it's no longer in commands dir
        let commands = watcher.check_new_commands().unwrap();
        assert_eq!(commands.len(), 0);

        // Verify it's in done dir
        assert!(root.join(".commands/done/test-cmd-2.json").exists());
    }

    #[test]
    fn test_status_filesystem_stats() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let mut status = ScratchStatus::new(root).unwrap();
        status.compute_filesystem_stats(root).unwrap();

        // These should have reasonable values on any filesystem
        assert!(status.total_bytes > 0);
        assert!(status.free_bytes <= status.total_bytes);
        assert!(status.used_pct >= 0.0 && status.used_pct <= 100.0);
    }

    #[test]
    fn test_refuse_new_file_prevents_creation() {
        use crate::scratch::{BackendPreference, ScratchDir};

        let temp_dir = test_root();
        let root = temp_dir.path();

        // Create refuse-new file
        fs::write(root.join(".refuse-new"), "emergency mode").unwrap();

        // Attempt to create a scratch directory
        let result = ScratchDir::with_backend_override(
            root.to_path_buf(),
            "test".to_string(),
            0,
            std::time::Duration::from_millis(50),
            BackendPreference::Auto,
        );

        assert!(result.is_err());
        if let Err(e) = result {
            let err_msg = format!("{}", e);
            assert!(err_msg.contains("emergency mode") || err_msg.contains("refused"));
        }
    }
}
