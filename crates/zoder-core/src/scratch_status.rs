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

    /// Write status file atomically with unique temp name
    pub fn save(&self, root: &Path) -> Result<()> {
        let status_path = root.join(".status.json");
        // Unique per process AND per call: two saves in the same second (the
        // same process, or threads of it) must never share a temp file, or
        // one writer truncates the other's file before its rename.
        static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let temp_path = root.join(format!(
            ".status.json.tmp{}-{}-{}",
            std::process::id(),
            now_unix(),
            SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));

        let json = serde_json::to_string_pretty(self)?;
        fs::write(&temp_path, &json)
            .with_context(|| format!("failed to write temp status: {}", temp_path.display()))?;

        fs::rename(&temp_path, &status_path)
            .with_context(|| format!("failed to rename status file: {}", status_path.display()))?;

        Ok(())
    }

    /// Compute filesystem statistics using statvfs via libc
    pub fn compute_filesystem_stats(&mut self, root: &Path) -> Result<()> {
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        use std::os::unix::ffi::OsStrExt;

        let path_cstr =
            CString::new(root.as_os_str().as_bytes()).context("path contains NUL byte")?;

        let mut stat = MaybeUninit::<libc::statvfs>::uninit();
        let result = unsafe { libc::statvfs(path_cstr.as_ptr(), stat.as_mut_ptr()) };

        if result != 0 {
            return Err(anyhow::anyhow!(
                "statvfs failed for {}: {}",
                root.display(),
                std::io::Error::last_os_error()
            ));
        }

        let stat = unsafe { stat.assume_init() };
        // The statvfs field widths differ by platform (the block and inode
        // counts are u32 on macOS and u64 on Linux), so widen them all to u64
        // explicitly. The casts are no-ops on Linux.
        #[allow(clippy::unnecessary_cast)]
        let (blocks, bavail, frsize, files, ffree) = (
            stat.f_blocks as u64,
            stat.f_bavail as u64,
            stat.f_frsize as u64,
            stat.f_files as u64,
            stat.f_ffree as u64,
        );
        let total = blocks.saturating_mul(frsize);
        let free = bavail.saturating_mul(frsize);
        let used = total.saturating_sub(free);

        self.total_bytes = total;
        self.free_bytes = free;
        self.used_pct = if total > 0 {
            (used as f64 / total as f64) * 100.0
        } else {
            0.0
        };

        if files > 0 {
            let inodes_used = files.saturating_sub(ffree);
            self.inodes_used_pct = (inodes_used as f64 / files as f64) * 100.0;
        }

        Ok(())
    }

    /// Detect filesystem type using statfs magic
    pub fn detect_filesystem(&mut self, root: &Path) -> Result<()> {
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        use std::os::unix::ffi::OsStrExt;

        let path_cstr =
            CString::new(root.as_os_str().as_bytes()).context("path contains NUL byte")?;

        let mut stat = MaybeUninit::<libc::statfs>::uninit();
        let result = unsafe { libc::statfs(path_cstr.as_ptr(), stat.as_mut_ptr()) };

        if result == 0 {
            let magic = unsafe { stat.assume_init().f_type };
            // Btrfs: 0x9123683e, ext4: 0xef53, xfs: 0x58465342
            match magic {
                0x9123683e => self.fs = "btrfs".to_string(),
                0xef53 => self.fs = "ext4".to_string(),
                0x58465342 => self.fs = "xfs".to_string(),
                _ => self.fs = "unknown".to_string(),
            }
        } else {
            self.fs = "unknown".to_string();
        }

        Ok(())
    }

    /// Collect run information from scratch directories.
    ///
    /// A single unreadable or unparseable sibling lease must never abort the
    /// whole refresh: the caller (`update` / `save`) runs after a sweep may
    /// already have removed real runs, and failing here would drop the
    /// refreshed statistics and, worse, stop the caller from recording the
    /// command it just honored (leaving a retry to run it again). Such
    /// directories are skipped; the rest of the scan proceeds.
    pub fn collect_runs(&mut self, root: &Path) -> Result<()> {
        let mut runs = Vec::new();
        let now = now_unix();

        // Scan root for live directories
        if root.exists() {
            for entry in fs::read_dir(root)? {
                let Ok(entry) = entry else { continue };
                let path = entry.path();

                // Skip symlinks and non-directories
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

                // Skip a lease that cannot be read or parsed rather than
                // failing the entire scan on one bad sibling.
                let lease: ScratchLease = match fs::read_to_string(&lease_path) {
                    Ok(content) => match serde_json::from_str(&content) {
                        Ok(lease) => lease,
                        Err(_) => continue,
                    },
                    Err(_) => continue,
                };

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

                // Skip symlinks and non-directories
                if path.is_symlink() || !path.is_dir() {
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
            // Skip symlinks - use symlink_metadata to check the entry itself
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    total += Self::dir_size(&path)?;
                }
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
            // Skip symlinks - use symlink_metadata to check the entry itself
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    total += Self::dir_size(&path)?;
                }
            }
        }

        self.keep_bytes = total;
        Ok(())
    }

    /// Update all statistics and save
    pub fn update(&mut self, root: &Path) -> Result<()> {
        self.refresh(root)?;
        self.save(root)
    }

    /// Recompute the live statistics in memory without writing the status
    /// file. Callers that do not hold the reap lock use this so they never
    /// overwrite a `last_command` recorded by a command running beside them.
    pub fn refresh(&mut self, root: &Path) -> Result<()> {
        self.updated_at = now_unix();
        self.compute_filesystem_stats(root)?;
        self.detect_filesystem(root)?;
        self.collect_runs(root)?;
        self.calculate_run_bytes(root)?;
        self.calculate_trash_bytes(root)?;
        self.calculate_keep_bytes(root)?;
        Ok(())
    }

    /// Get directory size iteratively to avoid stack overflow and handle symlinks safely
    fn dir_size(path: &Path) -> Result<u64> {
        let mut size = 0u64;
        let mut stack = vec![path.to_path_buf()];

        while let Some(current) = stack.pop() {
            // Get metadata once and use it for all checks
            let metadata = match fs::symlink_metadata(&current) {
                Ok(m) => m,
                Err(_) => continue,
            };

            // Skip symlinks entirely - use metadata.is_symlink() instead of
            // an extra syscall with current.is_symlink()
            if metadata.is_symlink() {
                continue;
            }

            if metadata.is_file() {
                size = size.saturating_add(metadata.len());
            } else if metadata.is_dir() {
                match fs::read_dir(&current) {
                    Ok(entries) => {
                        for entry in entries.flatten() {
                            let entry_path = entry.path();
                            // Get metadata once and use it for all checks
                            if let Ok(meta) = fs::symlink_metadata(&entry_path) {
                                // Skip symlinks using metadata check
                                if meta.is_symlink() {
                                    continue;
                                }
                                if meta.is_dir() {
                                    stack.push(entry_path);
                                } else if meta.is_file() {
                                    size = size.saturating_add(meta.len());
                                }
                            }
                        }
                    }
                    Err(_) => continue,
                }
            }
        }

        Ok(size)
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

    /// Validate command id is safe (no path separators, no traversal)
    pub fn validate(&self) -> Result<()> {
        validate_command_id(&self.id)
    }
}

/// How long `lock_reap_command` waits for another reap command to finish.
const REAP_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(900);

/// Take the exclusive per-root lock that serializes reap commands.
///
/// A reap command reads `.status.json`, decides whether its id was already
/// honored, sweeps, and records the id. Run by two callers at once (a retried
/// Hive command racing the original) the check-then-record cycle would let
/// both sweep and the later save overwrite the first result. Holding this
/// lock across the whole command makes the second caller wait, then see the
/// recorded id and replay it. The lock is released when the returned `File`
/// is dropped (also on error, panic, or process death), so a crashed command
/// never blocks the next one. Waits up to 15 minutes, then fails.
#[cfg(unix)]
pub fn lock_reap_command(root: &Path) -> Result<fs::File> {
    let (file, lock_path) = open_reap_lock(root)?;
    let started = std::time::Instant::now();
    loop {
        if try_flock(&file, &lock_path)? {
            return Ok(file);
        }
        if started.elapsed() >= REAP_LOCK_WAIT {
            return Err(anyhow::anyhow!(
                "another reap command held {} for over {}s",
                lock_path.display(),
                REAP_LOCK_WAIT.as_secs()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Take the reap lock only if it is free right now (`None` when a command
/// holds it). `zoder scratch status` uses this: it persists the refreshed
/// status only while no command is running, and otherwise just reports.
#[cfg(unix)]
pub fn try_lock_reap_command(root: &Path) -> Result<Option<fs::File>> {
    let (file, lock_path) = open_reap_lock(root)?;
    Ok(try_flock(&file, &lock_path)?.then_some(file))
}

#[cfg(unix)]
fn open_reap_lock(root: &Path) -> Result<(fs::File, PathBuf)> {
    let lock_path = root.join(".reap-command.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open reap lock {}", lock_path.display()))?;
    Ok((file, lock_path))
}

/// One non-blocking flock attempt: `Ok(true)` taken, `Ok(false)` held elsewhere.
#[cfg(unix)]
fn try_flock(file: &fs::File, lock_path: &Path) -> Result<bool> {
    use std::os::unix::io::AsRawFd;

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(false);
    }
    Err(anyhow::anyhow!(
        "failed to lock {}: {}",
        lock_path.display(),
        err
    ))
}

/// Validate that a command ID is safe for use in file paths.
/// Rejects empty IDs, path separators, traversal sequences, and NUL bytes.
pub fn validate_command_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(anyhow::anyhow!("command id cannot be empty"));
    }
    if id.contains('/') || id.contains('\\') || id.contains("..") || id.contains('\0') {
        return Err(anyhow::anyhow!(
            "invalid command id: {} (must not contain path separators or traversal sequences)",
            id
        ));
    }
    // Also reject if it starts with a dot (hidden file convention)
    if id.starts_with('.') {
        return Err(anyhow::anyhow!(
            "invalid command id: {} (must not start with a dot)",
            id
        ));
    }
    Ok(())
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

    /// Mark command as done (move to done/).
    ///
    /// The rename is attempted directly instead of behind an `exists()`
    /// check: a check-then-rename pair is a TOCTOU race (another process can
    /// move or delete the file between the two calls). A missing source file
    /// is treated as "already acknowledged" and is NOT an error, so a
    /// duplicate acknowledgment can never crash the watcher; any other
    /// rename failure is returned to the caller.
    pub fn mark_done(&self, id: &str) -> Result<()> {
        // Strictly validate the ID before any file operation
        validate_command_id(id)?;

        let src = self.commands_dir.join(format!("{}.json", id));
        let dst = self.done_dir.join(format!("{}.json", id));

        match fs::rename(&src, &dst) {
            Ok(()) => {
                // Cleanup old done files: keep only the 50 most recent
                self.cleanup_done_dir()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Already acknowledged (or never queued): idempotent no-op.
            }
            Err(e) => {
                return Err(e).with_context(|| format!("failed to move command {} into done/", id));
            }
        }

        Ok(())
    }

    /// Clean up the done directory, keeping only the 50 most recent files.
    ///
    /// Files are ranked by modification time with a deterministic tie-break
    /// on the file name, so the "keep 50" choice is stable even when several
    /// files share the same mtime. Only files are considered; subdirectories
    /// (there are none by design) are ignored rather than deleted.
    fn cleanup_done_dir(&self) -> Result<()> {
        const KEEP: usize = 50;

        let mut done_files: Vec<(std::time::SystemTime, std::string::String, PathBuf)> =
            fs::read_dir(&self.done_dir)?
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let path = e.path();
                    let meta = e.metadata().ok()?;
                    if !meta.is_file() {
                        return None;
                    }
                    if path.extension().and_then(|s| s.to_str()) != Some("json") {
                        return None;
                    }
                    let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    let name = path.file_name()?.to_string_lossy().to_string();
                    Some((modified, name, path))
                })
                .collect();

        // Only clean up when over the cap
        if done_files.len() <= KEEP {
            return Ok(());
        }

        // Ascending by (mtime, name): the tie-break on name makes the
        // selection deterministic when mtimes collide.
        done_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        // Remove the oldest entries beyond the cap; a file that vanished
        // between listing and removal is not an error.
        for (_, _, path) in done_files.iter().take(done_files.len() - KEEP) {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("failed to prune an old done command"),
            }
        }

        Ok(())
    }

    /// Write command file atomically (used by tests and worker)
    pub fn write_command(&self, cmd: &ScratchReapCommand) -> Result<()> {
        // Validate before writing
        cmd.validate()?;

        self.ensure_dirs()?;

        // Write to a unique temp file first, then rename for atomicity. The
        // temp name carries the pid and the current second so two writers
        // never clobber each other's temp file mid-rename.
        let temp_path = self.commands_dir.join(format!(
            "{}.json.tmp{}-{}",
            cmd.id,
            std::process::id(),
            now_unix()
        ));
        let final_path = self.commands_dir.join(format!("{}.json", cmd.id));

        let json = serde_json::to_string_pretty(cmd)?;
        fs::write(&temp_path, &json)
            .with_context(|| format!("failed to write temp command: {}", temp_path.display()))?;

        fs::rename(&temp_path, &final_path)
            .with_context(|| format!("failed to rename command file: {}", final_path.display()))?;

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
        // Valid IDs
        let valid_cmd = ScratchReapCommand {
            id: "valid-id-123".to_string(),
            requested_at: 1000,
            level: "normal".to_string(),
            target_free_pct: 25,
            older_than_s: 7200,
        };
        assert!(valid_cmd.validate().is_ok());

        // Invalid IDs
        for invalid_id in [
            "../escape",
            "path/separator",
            "back\\slash",
            ".hidden",
            "",
            "nul\0byte",
        ] {
            let invalid_cmd = ScratchReapCommand {
                id: invalid_id.to_string(),
                requested_at: 1000,
                level: "normal".to_string(),
                target_free_pct: 25,
                older_than_s: 7200,
            };
            assert!(
                invalid_cmd.validate().is_err(),
                "id {:?} should be rejected",
                invalid_id
            );
        }
    }

    #[test]
    fn test_validate_command_id_directly() {
        assert!(validate_command_id("abc-123").is_ok());
        assert!(validate_command_id("uuid-format-550e8400-e29b-41d4-a716").is_ok());

        assert!(validate_command_id("").is_err());
        assert!(validate_command_id("../etc/passwd").is_err());
        assert!(validate_command_id("foo/bar").is_err());
        assert!(validate_command_id("foo\\bar").is_err());
        assert!(validate_command_id(".dotfile").is_err());
        assert!(validate_command_id("nul\0byte").is_err());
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
    fn test_mark_done_rejects_invalid_id() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        // These should all fail validation
        for invalid_id in ["../escape", "foo/bar", ".hidden", ""] {
            let result = watcher.mark_done(invalid_id);
            assert!(
                result.is_err(),
                "mark_done should reject invalid id {:?}",
                invalid_id
            );
        }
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
    fn test_detect_filesystem() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let mut status = ScratchStatus::new(root).unwrap();
        status.detect_filesystem(root).unwrap();

        // Should be one of the known values or "unknown"
        assert!(
            status.fs == "btrfs"
                || status.fs == "ext4"
                || status.fs == "xfs"
                || status.fs == "unknown",
            "unexpected fs value: {}",
            status.fs
        );
    }

    #[test]
    fn test_dir_size_iterative_no_stack_overflow() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        // Create a deeply nested directory structure (but not too deep to avoid test slowness)
        let mut deep_path = root.join("deep");
        for i in 0..100 {
            deep_path = deep_path.join(format!("level{}", i));
        }
        fs::create_dir_all(&deep_path).unwrap();
        fs::write(deep_path.join("file.txt"), "content").unwrap();

        // This should complete without stack overflow
        let size = ScratchStatus::dir_size(&root.join("deep")).unwrap();
        assert!(
            size > 0,
            "dir_size should return positive size for non-empty tree"
        );
    }

    #[test]
    fn test_dir_size_skips_symlinks() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        // Create a real directory with a file
        fs::create_dir_all(root.join("real")).unwrap();
        fs::write(root.join("real/file.txt"), "12345").unwrap();

        // Create a symlink to it
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        }

        let size = ScratchStatus::dir_size(root).unwrap();

        // The symlink target's content should be counted once, but the symlink itself shouldn't cause issues
        assert!(size >= 5, "size should account for real files");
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
            assert!(
                err_msg.contains("emergency mode") || err_msg.contains("refused"),
                "error message should mention refusal: {}",
                err_msg
            );
        }
    }

    #[test]
    fn test_cleanup_done_dir_keeps_50() {
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        // Create 60 done files
        for i in 0..60 {
            let path = root
                .join(".commands/done")
                .join(format!("cmd-{:03}.json", i));
            fs::write(&path, "{}").unwrap();

            // Small delay to ensure different mtimes
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Trigger cleanup
        watcher.cleanup_done_dir().unwrap();

        // Count remaining files
        let remaining = fs::read_dir(root.join(".commands/done"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .count();

        assert_eq!(remaining, 50, "should keep exactly 50 files after cleanup");
    }

    #[test]
    fn test_mark_done_idempotent_when_source_missing() {
        // Marking a command done when its file is not queued (already moved
        // by another process, or never written) must be a successful no-op,
        // not an error: a duplicate acknowledgment can never crash the
        // watcher or cause the command to be re-executed.
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        // No file was ever written for this id
        watcher
            .mark_done("never-queued-cmd")
            .expect("mark_done on a missing source must be a no-op, not an error");

        // Nothing was created in done/ either
        let done_count = fs::read_dir(root.join(".commands/done"))
            .unwrap()
            .filter_map(|e| e.ok())
            .count();
        assert_eq!(done_count, 0);
    }

    #[test]
    fn test_mark_done_moves_file_and_prunes() {
        // The normal path: a queued command is moved to done/ and the done
        // directory stays capped at 50 files.
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        // Pre-populate done/ with 50 old files
        for i in 0..50 {
            let path = root
                .join(".commands/done")
                .join(format!("old-{:03}.json", i));
            fs::write(&path, "{}").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Queue and mark one new command
        let cmd = ScratchReapCommand {
            id: "fresh-cmd".to_string(),
            requested_at: 1000,
            level: "normal".to_string(),
            target_free_pct: 25,
            older_than_s: 7200,
        };
        watcher.write_command(&cmd).unwrap();
        watcher.mark_done("fresh-cmd").unwrap();

        // The new command is in done/, and the cap held at 50
        assert!(root.join(".commands/done/fresh-cmd.json").exists());
        let remaining = fs::read_dir(root.join(".commands/done"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .count();
        assert_eq!(remaining, 50, "done/ must stay capped at 50 files");
    }

    #[test]
    fn test_cleanup_done_dir_deterministic_with_equal_mtimes() {
        // When many files share the same mtime, the tie-break on file name
        // keeps the "keep 50" choice deterministic: the newest NAMES survive,
        // the oldest names are pruned, every run.
        let temp_dir = test_root();
        let root = temp_dir.path();

        let watcher = CommandWatcher::new(root.to_path_buf());
        watcher.ensure_dirs().unwrap();

        // Create 60 files all with the SAME mtime by writing them, then
        // setting an identical timestamp on all of them.
        let done_dir = root.join(".commands/done");
        for i in 0..60 {
            let path = done_dir.join(format!("cmd-{:03}.json", i));
            fs::write(&path, "{}").unwrap();
        }
        let fixed =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        #[cfg(unix)]
        {
            for entry in fs::read_dir(&done_dir).unwrap() {
                let entry = entry.unwrap();
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(entry.path())
                    .unwrap();
                let times = std::fs::FileTimes::new().set_modified(fixed);
                file.set_times(times).unwrap();
            }
        }

        // Run cleanup twice: both runs must keep the same 50 files
        // (names cmd-010..cmd-059 survive the ascending-name tie-break).
        watcher.cleanup_done_dir().unwrap();
        let mut first_run: Vec<String> = fs::read_dir(&done_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        first_run.sort();
        assert_eq!(first_run.len(), 50);

        watcher.cleanup_done_dir().unwrap();
        let mut second_run: Vec<String> = fs::read_dir(&done_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        second_run.sort();

        assert_eq!(first_run, second_run, "cleanup must be deterministic");
        // The 50 lexicographically largest names survive (ascending sort,
        // oldest-by-name pruned first).
        assert!(first_run.contains(&"cmd-059.json".to_string()));
        assert!(!first_run.contains(&"cmd-000.json".to_string()));
    }

    #[test]
    fn test_collect_runs_skips_unreadable_sibling_lease() {
        // One corrupt lease must not abort collection: the healthy run is
        // still recorded and `update` completes (so a command that already
        // swept can still record its id and last_command).
        let temp_dir = test_root();
        let root = temp_dir.path();

        fs::create_dir_all(root.join("good-run")).unwrap();
        fs::write(
            root.join("good-run/.zoder-scratch.json"),
            serde_json::to_string(&ScratchLease {
                version: 1,
                pid: 4321,
                host: "test".to_string(),
                start_unix: 1000,
                heartbeat_unix: 2000,
                kept_unix: None,
                job_id: Some("job-good".to_string()),
                repo: None,
                branch: None,
                purpose: "build".to_string(),
                state: ScratchState::Running,
                cap_bytes: 0,
            })
            .unwrap(),
        )
        .unwrap();

        fs::create_dir_all(root.join("bad-run")).unwrap();
        fs::write(root.join("bad-run/.zoder-scratch.json"), "{ not json").unwrap();

        let mut status = ScratchStatus::new(root).unwrap();
        status
            .collect_runs(root)
            .expect("a single corrupt sibling lease must not fail the scan");

        assert_eq!(status.runs.len(), 1, "the healthy run must be collected");
        assert_eq!(status.runs[0].job_id.as_deref(), Some("job-good"));

        // A full update (used after a sweep) also completes.
        status
            .update(root)
            .expect("update must tolerate an unreadable sibling lease");
    }

    #[test]
    fn concurrent_saves_never_share_a_temp_file_and_leave_none_behind() {
        let guard = test_root();
        let root = guard.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let r = root.clone();
                std::thread::spawn(move || {
                    let status = ScratchStatus::new(&r).unwrap();
                    for _ in 0..25 {
                        status.save(&r).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        ScratchStatus::load(&root).expect("the status file is whole after racing saves");
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".status.json.tmp")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }
}
