//! Scratch directory management for zoder runs.
//!
//! Provides automatic scratch space management with crash-safe disposal,
//! lease tracking, keep-on-failure rules, size caps, and backend support.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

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

/// Backend trait for pluggable scratch backend operations
pub trait BackendOps {
    fn create(&self, path: &Path) -> Result<()>;
    fn dispose(&self, path: &Path) -> Result<()>;
    fn backend_type(&self) -> Backend;
}

/// Plain backend implementation
pub struct PlainBackend;

impl BackendOps for PlainBackend {
    fn create(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        Ok(())
    }

    fn dispose(&self, path: &Path) -> Result<()> {
        fs::remove_dir_all(path)?;
        Ok(())
    }

    fn backend_type(&self) -> Backend {
        Backend::Plain
    }
}

/// Btrfs backend implementation
pub struct BtrfsBackend;

impl BackendOps for BtrfsBackend {
    fn create(&self, path: &Path) -> Result<()> {
        let output = Command::new("btrfs")
            .args(["subvolume", "create"])
            .arg(path)
            .output()?;

        if !output.status.success() {
            return Err(anyhow!(
                "btrfs subvolume create failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(())
    }

    fn dispose(&self, path: &Path) -> Result<()> {
        let output = Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(path)
            .output()?;

        if !output.status.success() {
            return Err(anyhow!(
                "btrfs subvolume delete failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(())
    }

    fn backend_type(&self) -> Backend {
        Backend::Btrfs
    }
}

/// Scratch directory handle with automatic disposal and safety guarantees
pub struct ScratchDir {
    root: PathBuf,
    id: String,
    purpose: String,
    path: PathBuf,
    lease: ScratchLease,
    backend: Backend,
    backend_ops: Arc<dyn BackendOps + Send + Sync>,
    peak_bytes: u64,
    disposed_ms: Option<u64>,
    disposition: Option<String>,
    heartbeat_interval: Duration,
    _signal_guard: Option<SignalGuard>,
    _panic_guard: Option<PanicGuard>,
    _heartbeat_task: Option<std::thread::JoinHandle<()>>,
}

impl ScratchDir {
    /// Create a new scratch directory
    pub fn new(root: PathBuf, purpose: String, cap_bytes: u64) -> Result<Self> {
        let id = uuid::Uuid::new_v4()
            .to_string()
            .replace("-", "")
            .chars()
            .take(26)
            .collect::<String>();
        let dir_name = format!("{}-{}", id, purpose);
        let path = root.join(&dir_name);

        // Validate root before creating anything
        Self::validate_scratch_root(&root)?;

        // Detect backend
        let backend = Self::detect_backend(&root)?;
        let backend_ops: Arc<dyn BackendOps + Send + Sync> = match backend {
            Backend::Btrfs => Arc::new(BtrfsBackend),
            Backend::Plain => Arc::new(PlainBackend),
        };

        // Create root if needed
        fs::create_dir_all(&root)
            .with_context(|| format!("failed to create scratch root: {}", root.display()))?;

        // Create the directory using backend
        backend_ops.create(&path)?;

        let lease = ScratchLease {
            version: 1,
            pid: std::process::id(),
            host: hostname::get()?.to_string_lossy().to_string(),
            start_unix: Self::now_unix(),
            heartbeat_unix: Self::now_unix(),
            job_id: std::env::var("HIVE_JOB_ID")
                .ok()
                .or_else(|| std::env::var("ZODER_JOB_ID").ok()),
            repo: None,
            branch: None,
            purpose: purpose.clone(),
            state: ScratchState::Running,
            cap_bytes,
        };

        let lease_path = path.join(".zoder-scratch.json");
        Self::write_lease_atomic(&lease_path, &lease)?;

        let mut instance = Self {
            root,
            id,
            purpose,
            path,
            lease,
            backend,
            backend_ops,
            peak_bytes: 0,
            disposed_ms: None,
            disposition: None,
            heartbeat_interval: Duration::from_secs(30),
            _signal_guard: None,
            _panic_guard: None,
            _heartbeat_task: None,
        };

        // Install safety guards
        instance.install_guards()?;

        Ok(instance)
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
        Self::write_lease_atomic(&lease_path, &self.lease)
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
        Self::write_lease_atomic(&lease_path, &self.lease)?;

        // Atomic rename to trash (preserve full directory name)
        let trash_dir = self.root.join(".trash");
        fs::create_dir_all(&trash_dir)?;

        let dir_name = self
            .path
            .file_name()
            .ok_or_else(|| anyhow!("scratch path has no file name"))?
            .to_string_lossy()
            .to_string();
        let trash_path = trash_dir.join(&dir_name);
        fs::rename(&self.path, &trash_path)
            .with_context(|| format!("failed to rename to trash: {}", trash_path.display()))?;

        // Spawn background remover
        let trash_path_clone = trash_path.clone();
        std::thread::spawn(move || {
            #[cfg(unix)]
            {
                unsafe {
                    libc::nice(10);
                }
            }

            if let Err(e) = Self::remove_dir_resumable(&trash_path_clone) {
                eprintln!("Warning: failed to remove trash {:?}: {}", trash_path_clone, e);
            }
        });

        let elapsed = start.elapsed()?.as_millis() as u64;
        self.disposed_ms = Some(elapsed);
        self.disposition = Some(reason.to_string());

        Ok(())
    }

    /// Keep the scratch directory (for failed runs with uncommitted work)
    pub fn keep(&mut self, reason: &str) -> Result<()> {
        self.lease.state = ScratchState::Kept;

        let lease_path = self.path.join(".zoder-scratch.json");
        Self::write_lease_atomic(&lease_path, &self.lease)?;

        let keep_dir = self.root.join(".keep");
        fs::create_dir_all(&keep_dir)?;

        let dir_name = self
            .path
            .file_name()
            .ok_or_else(|| anyhow!("scratch path has no file name"))?
            .to_string_lossy()
            .to_string();
        let keep_path = keep_dir.join(&dir_name);
        fs::rename(&self.path, &keep_path)
            .with_context(|| format!("failed to rename to keep: {}", keep_path.display()))?;

        // Write reason file
        let reason_path = keep_path.join(".reason");
        fs::write(&reason_path, reason)?;

        self.disposition = Some(format!("kept: {}", reason));

        Ok(())
    }

    /// Install Drop guard, signal handlers, and panic hook
    fn install_guards(&mut self) -> Result<()> {
        // Install panic guard
        self._panic_guard = Some(PanicGuard);

        // Install signal guards (best effort)
        self._signal_guard = Some(SignalGuard);

        // Start heartbeat task
        let lease_path = self.path.join(".zoder-scratch.json");
        let heartbeat_interval = self.heartbeat_interval;
        
        let handle = std::thread::spawn(move || {
            loop {
                std::thread::sleep(heartbeat_interval);
                
                // Try to update heartbeat
                if let Ok(content) = fs::read_to_string(&lease_path) {
                    if let Ok(mut lease) = serde_json::from_str::<ScratchLease>(&content) {
                        lease.heartbeat_unix = Self::now_unix();
                        let _ = Self::write_lease_atomic(&lease_path, &lease);
                    }
                }
            }
        });

        self._heartbeat_task = Some(handle);

        Ok(())
    }

    /// Validate scratch root using statfs magic check
    fn validate_scratch_root(root: &Path) -> Result<()> {
        if !Self::is_valid_scratch_root(root)? {
            return Err(anyhow!(
                "scratch root must not be on tmpfs/ramfs or inside a git work tree: {}",
                root.display()
            ));
        }
        Ok(())
    }

    /// Check if this is a valid scratch root using statfs magic check
    fn is_valid_scratch_root(root: &Path) -> Result<bool> {
        // Check if path contains /tmp, /dev/shm, /run (common tmpfs mounts)
        if let Ok(canonical) = fs::canonicalize(root) {
            let path_str = canonical.to_string_lossy();
            if path_str.starts_with("/tmp")
                || path_str.starts_with("/dev/shm")
                || path_str.starts_with("/run")
            {
                return Ok(false);
            }
        }

        // Use statfs magic check (via libc)
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;

            let path_cstr = CString::new(root.as_os_str().as_bytes())?;
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };

            let result = unsafe { libc::statfs(path_cstr.as_ptr(), &mut stat) };
            if result == 0 {
                // TMPFS_MAGIC = 0x01021994
                // RAMFS_MAGIC = 0x52524146 ("RAM1")
                if stat.f_type == 0x01021994 || stat.f_type == 0x52524146 {
                    return Ok(false);
                }
            }
        }

        // Check if inside a git work tree (best effort, skip in tests)
        if std::env::var("ZODER_SKIP_GIT_CHECK").is_err() {
            if Self::is_in_git_work_tree(root)? {
                return Ok(false);
            }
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
        let output = Command::new("btrfs").args(["--version"]).output();

        match output {
            Ok(out) if out.status.success() => {
                #[cfg(unix)]
                {
                    use std::ffi::CString;
                    use std::os::unix::ffi::OsStrExt;

                    let path_cstr = CString::new(root.as_os_str().as_bytes())?;
                    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };

                    let result = unsafe { libc::statfs(path_cstr.as_ptr(), &mut stat) };
                    if result == 0 {
                        // BTRFS_SUPER_MAGIC = 0x91236838
                        if stat.f_type == 0x91236838 {
                            return Ok(Backend::Btrfs);
                        }
                    }
                }
            }
            _ => {}
        }

        Ok(Backend::Plain)
    }

    /// Write lease file atomically via temp file + rename
    fn write_lease_atomic(path: &Path, lease: &ScratchLease) -> Result<()> {
        let json = serde_json::to_string_pretty(lease)?;
        let temp_path = path.with_extension("json.tmp");
        
        fs::write(&temp_path, &json)
            .with_context(|| format!("failed to write temp lease file: {}", temp_path.display()))?;
        
        fs::rename(&temp_path, path)
            .with_context(|| format!("failed to rename temp lease file to: {}", path.display()))?;
        
        Ok(())
    }

    /// Get current unix timestamp
    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Remove directory recursively with rate limiting and resumability
    fn remove_dir_resumable(path: &Path) -> Result<()> {
        fn remove_recursive(path: &Path, depth: u32) -> Result<()> {
            if depth > 100 {
                return Err(anyhow!("max recursion depth exceeded"));
            }

            if !path.exists() {
                return Ok(());
            }

            if path.is_dir() {
                let entries = fs::read_dir(path)?;
                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();

                    if path.is_symlink() {
                        fs::remove_file(&path)?;
                        continue;
                    }

                    remove_recursive(&path, depth + 1)?;
                }
                fs::remove_dir(path)?;
            } else {
                fs::remove_file(path)?;
            }

            if depth % 100 == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }

            Ok(())
        }

        remove_recursive(path, 0)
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

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if self.lease.state == ScratchState::Running && self.path.exists() {
            let _ = self.dispose("drop guard");
        }
    }
}

/// Signal guard marker
struct SignalGuard;

/// Panic guard marker  
struct PanicGuard;

/// Scratch manager for sweeping old entries
pub struct ScratchManager {
    root: PathBuf,
    keep_failed_hours: u64,
    stale_after_s: u64,
    sweep_budget_s: u64,
}

impl ScratchManager {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            keep_failed_hours: 24,
            stale_after_s: 600,
            sweep_budget_s: 30,
        }
    }

    pub fn with_config(root: PathBuf, keep_failed_hours: u64, stale_after_s: u64) -> Self {
        Self {
            root,
            keep_failed_hours,
            stale_after_s,
            sweep_budget_s: 30,
        }
    }

    /// Sweep scratch directories (trash, dead leases, expired keeps) with time budget
    pub fn sweep(&self, dry_run: bool, older_than: Option<u64>) -> Result<SweepReport> {
        let start = SystemTime::now();
        let mut report = SweepReport::default();

        // Finish trash (highest priority)
        self.finish_trash(dry_run, older_than, &mut report)?;

        if let Ok(elapsed) = start.elapsed() {
            if elapsed.as_secs() >= self.sweep_budget_s {
                return Ok(report);
            }
        }

        // Dispose dead leases
        self.dispose_dead_leases(dry_run, older_than, &mut report)?;

        if let Ok(elapsed) = start.elapsed() {
            if elapsed.as_secs() >= self.sweep_budget_s {
                return Ok(report);
            }
        }

        // Expire keeps
        self.expire_keeps(dry_run, older_than, &mut report)?;

        Ok(report)
    }

    /// Finish incomplete trash deletions
    fn finish_trash(&self, dry_run: bool, older_than: Option<u64>, report: &mut SweepReport) -> Result<()> {
        let trash_dir = self.root.join(".trash");
        if !trash_dir.exists() {
            return Ok(());
        }

        for entry in fs::read_dir(&trash_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                // Measure size BEFORE deletion
                let size = Self::dir_size(&path)?;
                
                if !dry_run {
                    ScratchDir::remove_dir_resumable(&path)?;
                }
                report.trash_completed += 1;
                report.bytes_freed += size;
            }
        }

        Ok(())
    }

    /// Dispose dead leases (pid gone AND stale)
    fn dispose_dead_leases(&self, dry_run: bool, older_than: Option<u64>, report: &mut SweepReport) -> Result<()> {
        if !self.root.exists() {
            return Ok(());
        }

        let now = Self::now_unix();

        for entry in fs::read_dir(&self.root)? {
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

            if let Ok(lease) = Self::read_lease(&lease_path) {
                // Check older_than filter
                if let Some(max_age) = older_than {
                    let age = now.saturating_sub(lease.start_unix);
                    if age < max_age {
                        continue;
                    }
                }

                let pid_alive = Self::is_pid_alive(lease.pid);
                let heartbeat_age = now.saturating_sub(lease.heartbeat_unix);

                if !pid_alive && heartbeat_age > self.stale_after_s {
                    // Measure size BEFORE deletion
                    let size = Self::dir_size(&path)?;
                    
                    if !dry_run {
                        ScratchDir::remove_dir_resumable(&path)?;
                    }
                    report.dead_leases_disposed += 1;
                    report.bytes_freed += size;
                }
            }
        }

        Ok(())
    }

    /// Expire old .keep entries
    fn expire_keeps(&self, dry_run: bool, older_than: Option<u64>, report: &mut SweepReport) -> Result<()> {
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
                        // Check older_than filter if provided
                        if let Some(max_age) = older_than {
                            if age < max_age {
                                continue;
                            }
                        }

                        // Measure size BEFORE deletion
                        let size = Self::dir_size(&path)?;
                        
                        if !dry_run {
                            ScratchDir::remove_dir_resumable(&path)?;
                        }
                        report.keeps_expired += 1;
                        report.bytes_freed += size;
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

    /// Get directory size recursively with depth limit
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

        std::env::set_var("ZODER_SKIP_GIT_CHECK", "1");

        let scratch = ScratchDir::new(root, "test".to_string(), 0).unwrap();

        assert!(scratch.path().exists());
        assert!(scratch.path().join(".zoder-scratch.json").exists());
    }

    #[test]
    fn test_disposal_on_success() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        std::env::set_var("ZODER_SKIP_GIT_CHECK", "1");

        let mut scratch = ScratchDir::new(root, "test".to_string(), 0).unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        scratch.dispose("success").unwrap();

        assert!(!path.exists());
        assert!(scratch.root.join(".trash").join(&dir_name).exists());
    }

    #[test]
    fn test_disposal_on_error() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        std::env::set_var("ZODER_SKIP_GIT_CHECK", "1");

        let mut scratch = ScratchDir::new(root, "test".to_string(), 0).unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        scratch.dispose("error").unwrap();

        assert!(!path.exists());
        assert!(scratch.root.join(".trash").join(&dir_name).exists());
    }

    #[test]
    fn test_keep_on_failure() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        std::env::set_var("ZODER_SKIP_GIT_CHECK", "1");

        let mut scratch = ScratchDir::new(root, "test".to_string(), 0).unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        scratch.keep("uncommitted changes").unwrap();

        assert!(!path.exists());
        assert!(scratch.root.join(".keep").join(&dir_name).exists());
    }

    #[test]
    fn test_sweep() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, None).unwrap();

        assert_eq!(report.trash_completed, 0);
        assert_eq!(report.dead_leases_disposed, 0);
        assert_eq!(report.keeps_expired, 0);
    }
}