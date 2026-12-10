//! Process-wide runtime and idle watchdogs for long-running commands.
//!
//! The watchdog is disabled when both budgets are unset. A positive budget
//! bounds the job even while it is blocked in an uninterruptible wait. Activity
//! observers only reset the idle clock; cancellation has a separate channel.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{json, Value};
use tokio::sync::Notify;

/// Distinct process exit code reserved for watchdog termination.
pub const WATCHDOG_EXIT_CODE: i32 = 71;

/// Exit code requested by the existing SIGTERM cleanup path.
pub const SIGTERM_EXIT_CODE: i32 = 143;

/// Why a watchdog diagnostic was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogReason {
    MaxRuntime,
    MaxIdle,
    Signal,
}

impl WatchdogReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaxRuntime => "max_runtime",
            Self::MaxIdle => "max_idle",
            Self::Signal => "signal",
        }
    }
}

/// Operator-configured job watchdog budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatchdogConfig {
    pub max_runtime: Option<Duration>,
    pub max_idle: Option<Duration>,
}

impl WatchdogConfig {
    pub fn new(max_runtime: Option<Duration>, max_idle: Option<Duration>) -> Self {
        Self {
            max_runtime,
            max_idle,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.max_runtime.is_some() || self.max_idle.is_some()
    }
}

/// Resolve positive whole-second budgets from CLI overrides and environment
/// variables. Unset or zero remains disabled. Invalid environment values are
/// ignored so a typo cannot silently introduce a new termination policy.
pub fn config_from_sources(
    max_runtime_flag: Option<u64>,
    max_idle_flag: Option<u64>,
    max_runtime_env: Option<&str>,
    max_idle_env: Option<&str>,
) -> WatchdogConfig {
    WatchdogConfig {
        max_runtime: positive_duration(max_runtime_flag.or_else(|| parse_env(max_runtime_env))),
        max_idle: positive_duration(max_idle_flag.or_else(|| parse_env(max_idle_env))),
    }
}

fn parse_env(value: Option<&str>) -> Option<u64> {
    value?.trim().parse().ok()
}

fn positive_duration(secs: Option<u64>) -> Option<Duration> {
    Some(Duration::from_secs(secs?)).filter(|duration| !duration.is_zero())
}

/// Live state used by every structured watchdog diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WatchdogState {
    pub command: String,
    pub phase: String,
    pub task_states: Vec<String>,
    pub held_permits: Vec<String>,
    pub iteration: usize,
    pub session_states: Vec<(String, String)>,
}

impl WatchdogState {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            phase: String::new(),
            task_states: Vec::new(),
            held_permits: Vec::new(),
            iteration: 0,
            session_states: Vec::new(),
        }
    }

    pub fn to_json(&self, dump: &WatchdogDump) -> Value {
        let sessions: BTreeMap<_, _> = self.session_states.iter().cloned().collect();
        json!({
            "schema_version": 1,
            "kind": "zoder_watchdog",
            "reason": dump.reason.as_str(),
            "trigger": dump.trigger,
            "command": self.command,
            "phase": self.phase,
            "iteration": self.iteration,
            "task_states": self.task_states,
            "held_permits": self.held_permits,
            "sessions": sessions,
            "runtime_secs": dump.runtime_secs,
            "idle_secs": dump.idle_secs,
            "last_activity": dump.last_activity,
            "updated_ms": dump.updated_ms,
        })
    }
}

/// Immutable state captured for one structured diagnostic.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchdogDump {
    pub reason: WatchdogReason,
    pub trigger: String,
    pub runtime_secs: u64,
    pub idle_secs: u64,
    pub last_activity: Option<i64>,
    pub updated_ms: i64,
    pub state: WatchdogState,
}

impl WatchdogDump {
    pub fn to_json(&self) -> Value {
        self.state.to_json(self)
    }
}

/// An error returned after the watchdog emitted its diagnostic.
#[derive(Debug)]
pub struct WatchdogExit {
    pub code: i32,
    pub dump: WatchdogDump,
}

impl WatchdogExit {
    pub fn code(&self) -> i32 {
        self.code
    }
}

/// A thread-safe view of the active command, updated at safe phase boundaries.
pub struct RuntimeWatchdog {
    config: WatchdogConfig,
    started: Instant,
    started_at_ms: i64,
    state: Mutex<WatchdogState>,
    last_activity_ms: AtomicU64,
    activity_count: AtomicU64,
    cancellation: Notify,
}

impl RuntimeWatchdog {
    pub fn new(config: WatchdogConfig, command: impl Into<String>) -> Arc<Self> {
        let now_ms = Utc::now().timestamp_millis();
        let watchdog = Arc::new(Self {
            config,
            started: Instant::now(),
            started_at_ms: now_ms,
            state: Mutex::new(WatchdogState::new(command)),
            last_activity_ms: AtomicU64::new(u64::try_from(now_ms).unwrap_or(0)),
            activity_count: AtomicU64::new(0),
            cancellation: Notify::new(),
        });
        watchdog.update_state(|state| state.phase = "starting".to_string());
        watchdog
    }

    pub fn config(&self) -> WatchdogConfig {
        self.config
    }

    /// Record provider I/O, a tool call, or a file write. This resets only the
    /// idle clock. It never signals cancellation.
    pub fn notify_activity(&self) {
        let now_ms = current_time_ms();
        self.last_activity_ms
            .store(u64::try_from(now_ms).unwrap_or(0), Ordering::Relaxed);
        self.activity_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_task(&self, task: impl Into<String>) {
        self.update_state(|state| state.task_states.push(task.into()));
        self.notify_activity();
    }

    pub fn finish_task(&self, task: &str) {
        self.update_state(|state| {
            state.task_states.retain(|value| value != task);
        });
    }

    pub fn set_phase(&self, phase: impl Into<String>, iteration: usize) {
        self.update_state(|state| {
            state.phase = phase.into();
            state.iteration = iteration;
        });
    }

    pub fn note_session(&self, id: &str, session_state: &str) {
        let id = id.to_string();
        let session_state = session_state.to_string();
        self.update_state(|state| {
            if let Some(slot) = state
                .session_states
                .iter_mut()
                .find(|(existing, _)| *existing == id)
            {
                slot.1 = session_state;
            } else {
                state.session_states.push((id, session_state));
            }
        });
    }

    pub fn held_permits(&self) -> Vec<String> {
        self.lock_state().held_permits.clone()
    }

    pub fn set_held_permits(&self, permits: Vec<String>) {
        self.update_state(|state| state.held_permits = permits);
    }

    pub fn snapshot(&self) -> WatchdogState {
        self.lock_state().clone()
    }

    pub fn dump(&self, reason: WatchdogReason, trigger: impl Into<String>) -> WatchdogDump {
        let runtime_secs = self.started.elapsed().as_secs();
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        let idle_secs = current_time_ms().saturating_sub(i64::try_from(last).unwrap_or(0)) / 1000;
        WatchdogDump {
            reason,
            trigger: trigger.into(),
            runtime_secs,
            idle_secs: idle_secs.max(0) as u64,
            last_activity: i64::try_from(last).ok(),
            updated_ms: Utc::now().timestamp_millis(),
            state: self.snapshot(),
        }
    }

    /// Run a future under positive runtime/idle budgets. When both are unset,
    /// this awaits the future directly and cannot be cancelled by activity.
    pub async fn run<F, T>(&self, command: F) -> Result<T, WatchdogExit>
    where
        F: std::future::Future<Output = T>,
    {
        if !self.config.is_enabled() {
            return Ok(command.await);
        }

        let runtime_deadline = self
            .config
            .max_runtime
            .map(|limit| tokio::time::Instant::now() + limit);
        let mut future = Box::pin(command);

        loop {
            let runtime_armed = runtime_deadline;
            let idle_armed = self.config.max_idle;
            tokio::select! {
                biased;
                result = &mut future => return Ok(result),
                _ = async {
                    match runtime_armed {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => return Err(self.terminate(WatchdogReason::MaxRuntime, "max_runtime")),
                _ = async {
                    match idle_armed {
                        Some(limit) => {
                            // Sleep in bounded slices and re-read the activity
                            // clock after each slice. This keeps the timer exact
                            // across activity resets without pinning one long
                            // sleep or relying on an unsound future cast.
                            let slice = limit.min(Duration::from_millis(25));
                            loop {
                                if self.idle_expired() {
                                    break;
                                }
                                tokio::time::sleep(slice).await;
                            }
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if self.idle_expired() {
                        return Err(self.terminate(WatchdogReason::MaxIdle, "max_idle"));
                    }
                    // Activity landed while this select arm was pending. The
                    // next loop iteration rebuilds the timer from the fresh
                    // activity timestamp.
                }
            }
        }
    }

    /// Request cancellation after a signal has already been dumped. This is
    /// intentionally separate from `notify_activity`.
    pub fn request_cancellation(&self) {
        self.cancellation.notify_waiters();
    }

    /// Await cancellation emitted by `request_cancellation`. Used by command
    /// paths that need to unwind rather than terminate the process immediately.
    pub async fn cancelled(&self) {
        self.cancellation.notified().await;
    }

    /// Return whether the idle budget has elapsed since the latest activity.
    /// The inclusive comparison matters because the bounded timer slices can
    /// wake exactly at the deadline.
    fn idle_expired(&self) -> bool {
        let Some(limit) = self.config.max_idle else {
            return false;
        };
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        let last_i64 = i64::try_from(last).unwrap_or(0);
        let elapsed_ms = current_time_ms().saturating_sub(last_i64);
        Duration::from_millis(u64::try_from(elapsed_ms).unwrap_or(u64::MAX)) >= limit
    }

    fn terminate(&self, reason: WatchdogReason, trigger: &str) -> WatchdogExit {
        self.terminate_and_emit(reason, trigger)
    }

    fn terminate_and_emit(&self, reason: WatchdogReason, trigger: &str) -> WatchdogExit {
        let dump = self.dump(reason, trigger);
        emit_dump(&dump, self.started_at_ms);
        WatchdogExit {
            code: WATCHDOG_EXIT_CODE,
            dump,
        }
    }

    fn update_state(&self, update: impl FnOnce(&mut WatchdogState)) {
        update(&mut self.lock_state());
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, WatchdogState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn current_time_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Emit the same JSON line used for stderr and the job ledger.
pub fn emit_dump(dump: &WatchdogDump, started_at_ms: i64) {
    let line = dump.to_json().to_string();
    eprintln!("{line}");
    if let Some(path) = watchdog_ledger_path(started_at_ms) {
        append_watchdog_line(&path, &line);
    }
}

fn append_watchdog_line(path: &Path, line: &str) {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
        let _ = file.write_all(b"\n");
    }
}

/// Resolve the structured watchdog ledger beside the normal provider ledger.
/// A test may override it with `ZODER_WATCHDOG_LEDGER`.
pub fn watchdog_ledger_path(started_at_ms: i64) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ZODER_WATCHDOG_LEDGER") {
        return Some(PathBuf::from(path));
    }
    let ledger = std::env::var_os("ZODER_LEDGER_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            zoder_core::Config::load()
                .map(|config| config.ledger_path)
                .ok()
        })
        .or_else(|| {
            zoder_core::Config::home()
                .ok()
                .map(|home| home.join("ledger.jsonl"))
        })?;
    let stamp = started_at_ms.max(0);
    Some(ledger.with_extension(format!("watchdog-{stamp}.jsonl")))
}

static ACTIVE_WATCHDOG: OnceLock<Arc<RuntimeWatchdog>> = OnceLock::new();

/// Test-only replacement slot. It lets a test install a fresh watchdog while
/// the process-global signal task continues to resolve the active instance.
static TEST_WATCHDOG: Mutex<Option<Arc<RuntimeWatchdog>>> = Mutex::new(None);

fn set_current(watchdog: Arc<RuntimeWatchdog>) -> Result<(), Arc<RuntimeWatchdog>> {
    ACTIVE_WATCHDOG.set(watchdog).map_err(|watchdog| watchdog)
}

fn replace_current(watchdog: Arc<RuntimeWatchdog>) -> Option<Arc<RuntimeWatchdog>> {
    let mut guard = TEST_WATCHDOG.lock().unwrap_or_else(|error| error.into_inner());
    let previous = guard.clone();
    *guard = Some(Arc::clone(&watchdog));
    drop(guard);
    let _ = set_current(watchdog);
    previous
}

/// Resolve the watchdog used by the installed signal observers.
fn active_watchdog() -> Option<Arc<RuntimeWatchdog>> {
    let guard = TEST_WATCHDOG.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(watchdog) = guard.clone() {
        return Some(watchdog);
    }
    ACTIVE_WATCHDOG.get().cloned()
}

/// Restore the watchdog that was active before a nested/test installation.
/// Production installs only one watchdog per process; this is the supported
/// reset point for tests and any future caller that runs commands sequentially.
fn restore_current(previous: Option<Arc<RuntimeWatchdog>>) {
    let mut guard = TEST_WATCHDOG.lock().unwrap_or_else(|error| error.into_inner());
    *guard = previous;
}

/// Run `future` under the configured watchdog and install SIGUSR1/SIGTERM
/// behavior. A timeout emits the dump and returns a distinct nonzero exit code
/// after writing the diagnostic. SIGUSR1 emits the same dump without exiting.
/// SIGTERM emits the dump and exits with the established cleanup code 143 after
/// the process-wide reap handler has had a chance to run.
pub async fn run_command<F, T>(
    config: WatchdogConfig,
    command_name: impl Into<String>,
    future: F,
) -> Result<T, WatchdogExit>
where
    F: std::future::Future<Output = T>,
{
    let watchdog = RuntimeWatchdog::new(config, command_name);
    let previous = replace_current(Arc::clone(&watchdog));
    install_signal_handlers();
    match watchdog.run(future).await {
        Ok(value) => {
            restore_current(previous);
            Ok(value)
        }
        Err(exit) => {
            restore_current(previous);
            Err(exit)
        }
    }
}

/// Run the command and exit the process with the watchdog code when the
/// watchdog fires. The dump is already emitted by `run_command`; this
/// function only handles the process exit so `main` does not need to know
/// about `WatchdogExit`.
pub async fn run_command_or_exit<F, T>(
    config: WatchdogConfig,
    command_name: impl Into<String>,
    future: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    match run_command(config, command_name, future).await {
        Ok(value) => value,
        Err(exit) => {
            // The dump was already written to stderr and the ledger by
            // terminate_and_emit. Exit with the distinct watchdog code.
            std::process::exit(exit.code());
        }
    }
}

/// Install process-global signal observers for the active watchdog.
#[cfg(unix)]
fn install_signal_handlers() {
    use tokio::signal::unix::{signal, SignalKind};

    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    static SIGNALS_INSTALLED: OnceLock<()> = OnceLock::new();
    if SIGNALS_INSTALLED.set(()).is_err() {
        return;
    }

    let mut usr1 = signal(SignalKind::user_defined1()).ok();
    let mut term = signal(SignalKind::terminate()).ok();
    if usr1.is_none() && term.is_none() {
        return;
    }

    tokio::spawn(async move {
        loop {
            let watchdog = active_watchdog();
            tokio::select! {
                _ = async {
                    match &mut usr1 {
                        Some(signal) => {
                            signal.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(watchdog) = watchdog {
                        let dump = watchdog.dump(WatchdogReason::Signal, "SIGUSR1");
                        emit_dump(&dump, watchdog.started_at_ms);
                    }
                }
                _ = async {
                    match &mut term {
                        Some(signal) => {
                            signal.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(watchdog) = watchdog {
                        let dump = watchdog.dump(WatchdogReason::Signal, "SIGTERM");
                        emit_dump(&dump, watchdog.started_at_ms);
                        // Let the reaper's already-installed SIGTERM handler run
                        // its session-cancel/reap path, then retain its documented
                        // exit status when that handler is installed.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        std::process::exit(SIGTERM_EXIT_CODE);
                    }
                }
            }
        }
    });
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

/// Return the currently installed watchdog for activity/state instrumentation.
pub(crate) fn current_watchdog() -> Option<Arc<RuntimeWatchdog>> {
    active_watchdog()
}

#[cfg(test)]
pub fn install_for_test(watchdog: Arc<RuntimeWatchdog>) -> Option<Arc<RuntimeWatchdog>> {
    replace_current(watchdog)
}

/// Restore the process-global watchdog after a test installation.
#[cfg(test)]
pub fn restore_for_test(previous: Option<Arc<RuntimeWatchdog>>) {
    restore_current(previous)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_is_off_unless_positive() {
        let config = config_from_sources(None, None, None, Some("0"));
        assert_eq!(config, WatchdogConfig::default());

        let config = config_from_sources(Some(3), None, Some("9"), Some("bad"));
        assert_eq!(config.max_runtime, Some(Duration::from_secs(3)));
        assert_eq!(config.max_idle, Some(Duration::from_secs(9)));
    }

    #[tokio::test]
    async fn activity_never_cancels_a_disabled_watchdog() {
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "test");
        for _ in 0..10 {
            watchdog.notify_activity();
        }
        let _ = current_watchdog();
        let result = watchdog
            .run(async {
                tokio::task::yield_now().await;
                "completed"
            })
            .await
            .expect("a disabled watchdog must not cancel the command");
        assert_eq!(result, "completed");
    }

    #[tokio::test]
    async fn runtime_watchdog_fires_on_a_never_released_permit() {
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let held = gate.lock().await;
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(Some(Duration::from_millis(50)), None),
            "test",
        ));
        let previous = install_for_test(Arc::clone(&watchdog));
        watchdog.note_task("provider permit acquisition");
        watchdog.set_held_permits(vec!["hanzo-single-call".to_string()]);

        let result = watchdog
            .run(async move {
                let _held = held;
                gate.lock().await;
            })
            .await;
        restore_for_test(previous);
        let error = result.expect_err("the watchdog must fire");
        assert_eq!(error.code(), WATCHDOG_EXIT_CODE);
        assert_eq!(error.dump.reason, WatchdogReason::MaxRuntime);
        assert_eq!(error.dump.trigger, "max_runtime");
        assert!(error
            .dump
            .state
            .task_states
            .contains(&"provider permit acquisition".to_string()));
        assert_eq!(error.dump.state.held_permits, ["hanzo-single-call"]);
    }

    #[tokio::test]
    async fn idle_watchdog_resets_on_activity_and_then_fires() {
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(200))),
            "test",
        ));
        let previous = install_for_test(Arc::clone(&watchdog));
        let notifier = Arc::clone(&watchdog);
        tokio::spawn(async move {
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                notifier.notify_activity();
            }
        });
        let result = watchdog
            .run(async {
                tokio::time::sleep(Duration::from_millis(180)).await;
                "completed"
            })
            .await
            .expect("activity must reset the idle window");
        assert_eq!(result, "completed");

        restore_for_test(previous);
        let idle = RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(20))),
            "test",
        );
        let error = idle
            .run(std::future::pending::<()>())
            .await
            .expect_err("idle must fire");
        assert_eq!(error.code(), WATCHDOG_EXIT_CODE);
        assert_eq!(error.dump.reason, WatchdogReason::MaxIdle);
    }

    #[tokio::test]
    async fn idle_timer_restarts_after_an_activity_reset() {
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(60))),
            "test",
        ));
        let previous = install_for_test(Arc::clone(&watchdog));
        let activity = Arc::clone(&watchdog);
        let reset = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            activity.notify_activity();
            // Give the reset watcher time to re-arm after activity.
            tokio::time::sleep(Duration::from_millis(80)).await;
        });
        let started = std::time::Instant::now();
        let result = watchdog
            .run(async {
                tokio::time::sleep(Duration::from_millis(130)).await;
                "completed"
            })
            .await;
        reset.await.unwrap();
        restore_for_test(previous);
        let result = result.expect("reset activity must prevent a false idle expiry");
        assert_eq!(result, "completed");
        assert!(
            started.elapsed() >= Duration::from_millis(130),
            "the command must run to completion after an activity reset"
        );

        // A second watchdog proves the reset path also leaves a working timer
        // for a subsequent idle expiry.
        let armed = RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(20))),
            "test",
        );
        armed.notify_activity();
        let error = armed
            .run(std::future::pending::<()>())
            .await
            .expect_err("an armed idle timer must still expire");
        assert_eq!(error.code(), WATCHDOG_EXIT_CODE);
        assert_eq!(error.dump.reason, WatchdogReason::MaxIdle);
    }

    #[tokio::test]
    async fn signal_task_resolves_the_current_watchdog_after_reconfiguration() {
        // The production process installs one watchdog. This test verifies the
        // same resolution path used by the one-time signal task after a second
        // command configuration replaces the active watchdog.
        let first = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(Some(Duration::from_secs(1)), None),
            "first",
        ));
        let second = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(Some(Duration::from_secs(2)), None),
            "second",
        ));
        let previous = install_for_test(Arc::clone(&second));
        assert!(Arc::ptr_eq(
            &current_watchdog().expect("active watchdog"),
            &second
        ));
        first.note_task("stale");
        second.note_task("current");
        assert_eq!(
            second.snapshot().task_states,
            vec!["current".to_string()]
        );
        restore_for_test(previous);
    }

    #[tokio::test]
    async fn session_note_stores_the_supplied_state() {
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "loop");
        watchdog.note_session("session-1", "running");
        watchdog.note_session("session-1", "completed:success");
        assert_eq!(
            watchdog.snapshot().session_states,
            vec![("session-1".to_string(), "completed:success".to_string())]
        );
    }

    #[test]
    fn dump_contains_in_flight_tasks_and_held_permits() {
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "loop");
        watchdog.note_task("author");
        watchdog.set_held_permits(vec!["ledger".to_string()]);
        watchdog.note_session("session-1", "running");
        let dump = watchdog.dump(WatchdogReason::Signal, "SIGUSR1");
        let value = dump.to_json();
        assert_eq!(value["reason"], "signal");
        assert_eq!(value["task_states"][0], "author");
        assert_eq!(value["held_permits"][0], "ledger");
        assert_eq!(value["sessions"]["session-1"], "running");
    }

    #[tokio::test]
    async fn cancellation_wakes_only_the_explicit_waiter() {
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(Some(Duration::from_millis(30)), None),
            "test",
        ));
        let waiter = {
            let watchdog = Arc::clone(&watchdog);
            tokio::spawn(async move {
                watchdog.cancelled().await;
                true
            })
        };
        // Give the spawned task a chance to register its notification waiter.
        tokio::task::yield_now().await;
        watchdog.notify_activity();
        assert!(!waiter.is_finished(), "activity must not cancel the waiter");
        watchdog.request_cancellation();
        assert!(waiter.await.unwrap());
    }

    #[test]
    fn watchdog_exit_emits_one_json_line_to_the_selected_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("watchdog.jsonl");
        std::env::set_var("ZODER_WATCHDOG_LEDGER", &ledger);
        let _ = current_watchdog();
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "review");
        let exit = watchdog.terminate_and_emit(WatchdogReason::Signal, "SIGUSR1");
        let line = std::fs::read_to_string(&ledger).unwrap();
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(exit.code(), WATCHDOG_EXIT_CODE);
        assert_eq!(value["trigger"], "SIGUSR1");
        std::env::remove_var("ZODER_WATCHDOG_LEDGER");
    }
}