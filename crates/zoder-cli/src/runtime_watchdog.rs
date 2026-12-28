//! Process-wide runtime and idle watchdogs for long-running commands.
//!
//! The watchdog is disabled when both budgets are unset. A positive budget
//! bounds the job even while it is blocked in an uninterruptible wait. Activity
//! observers only reset the idle clock; cancellation has a separate channel.
//!
//! The own test suite below exercises the surface: the budget parsing, the
//! task/permit bookkeeping, the separate cancellation channel, the monotonic
//! idle clock, the bounded ledger write, the deterministic SIGTERM hand-off and
//! the bounded teardown of a spawned child on a watchdog exit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::reaper::{ReapPlan, WATCHDOG_TEARDOWN_BUDGET};

/// Distinct process exit code reserved for watchdog termination.
pub const WATCHDOG_EXIT_CODE: i32 = 71;

/// Exit code requested by the existing SIGTERM cleanup path.
pub const SIGTERM_EXIT_CODE: i32 = 143;

/// Upper bound on one ledger append. A diagnostic exit must never wait on a
/// hung filesystem longer than this.
pub const LEDGER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound on the hand-off between a signal and the process exit, so a
/// teardown that never finishes still ends the process.
pub const SIGNAL_HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);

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
    #[cfg_attr(not(test), allow(dead_code))]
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
    #[cfg_attr(not(test), allow(dead_code))]
    pub dump: WatchdogDump,
}

impl WatchdogExit {
    pub fn code(&self) -> i32 {
        self.code
    }
}

/// The exit action a fired watchdog runs once it has claimed the process exit.
///
/// Production uses [`process_exit_action`], which tears the run down (bounded)
/// and calls [`std::process::exit`]. A unit test injects a closure that records
/// the code instead, so the expiry can be asserted without killing the test
/// process. The action runs on the watchdog's dedicated timer thread, never on
/// the command's async task.
pub type ExitAction = Box<dyn Fn(i32) + Send + Sync>;

/// Default exit action: bounded teardown of what the run spawned, then
/// [`std::process::exit`] with the decided code.
///
/// The thread that runs this is a plain OS thread (see
/// [`RuntimeWatchdog::spawn_timer`]), so the bound is a plain thread deadline,
/// not an async timeout: the WHOLE teardown runs on its own thread with its own
/// current-thread runtime and the caller waits on a channel for
/// [`crate::reaper::watchdog_teardown_deadline`]. A hung config filesystem
/// inside the teardown (a stuck `Config::load`) therefore cannot keep the
/// watchdog from reaching `process::exit`: the deadline fires and the process
/// exits with the decided code, logging the cut-off.
pub fn process_exit_action(reap_plan: Option<ReapPlan>) -> ExitAction {
    Box::new(move |code| {
        let exit = move |cut_off: bool| {
            if cut_off {
                // Same JSON-mode split as `oplog!`, but written straight to
                // stderr: this can run on the timer thread after a hung
                // teardown, where a lazily installed tracing subscriber would
                // print nothing and the cut-off would go unrecorded.
                let deadline_ms = crate::reaper::watchdog_teardown_deadline().as_millis();
                match crate::telemetry::format() {
                    crate::telemetry::LogFormat::Human => eprintln!(
                        "[zoder] watchdog teardown did not finish within {deadline_ms} ms; \
                         exiting anyway"
                    ),
                    crate::telemetry::LogFormat::Json => eprintln!(
                        r#"{{"level":"info","component":"zoder","message":"watchdog teardown did not finish within {deadline_ms} ms; exiting anyway"}}"#
                    ),
                }
            }
            std::process::exit(code);
        };
        let plan = reap_plan.clone();
        let socket = crate::engine_socket_path();
        let finished = crate::reaper::run_teardown_bounded(
            crate::reaper::watchdog_teardown_deadline(),
            async move {
                crate::reaper::watchdog_teardown(plan, &socket, WATCHDOG_TEARDOWN_BUDGET).await;
            },
        );
        exit(!finished);
    })
}

/// Stop flag shared with the timer thread. Setting `stopped` and notifying the
/// condvar wakes the thread and lets it observe a finished command without a
/// fixed sleep.
#[derive(Default)]
struct TimerControl {
    stopped: std::sync::Mutex<bool>,
    condvar: Condvar,
}

impl TimerControl {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: std::sync::Mutex::new(false),
            condvar: Condvar::new(),
        })
    }

    /// Ask the timer thread to stop. Idempotent.
    fn stop(&self) {
        let mut guard = self
            .stopped
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = true;
        self.condvar.notify_all();
    }

    /// Wait `timeout` (or until woken by [`Self::stop`]). Returns the `stopped`
    /// flag read under the same lock, so a stop either shortens the wait or is
    /// observed here. A std `MutexGuard` is never held across an `.await`; this
    /// is a blocking thread wait, not async.
    fn wait(&self, timeout: Duration) -> bool {
        let guard = self
            .stopped
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (guard, _) = self
            .condvar
            .wait_timeout_while(guard, timeout, |stopped| !*stopped)
            .unwrap_or_else(|error| error.into_inner());
        *guard
    }
}

/// One timer thread. Dropping it stops the thread and joins it, so a finished
/// command never leaves the watchdog's own thread behind. `join` on an already
/// exited thread returns immediately.
struct TimerHandle {
    control: Arc<TimerControl>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl TimerHandle {
    fn stop_and_join(&mut self) {
        self.control.stop();
        if let Some(join) = self.join.take() {
            // A panic in the timer thread is contained here: it must not turn a
            // finished command into a crash. The exit, if it happened, already
            // called `process::exit`; this join only runs when it did not.
            let _ = join.join();
        }
    }
}

impl Drop for TimerHandle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// A thread-safe view of the active command, updated at safe phase boundaries.
///
/// The handle is a thin `Arc` over [`Shared`] so the dedicated timer thread can
/// own a clone of the same state and decide an expiry off the command task.
pub struct RuntimeWatchdog(Arc<Shared>);

impl std::ops::Deref for RuntimeWatchdog {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.0
    }
}

/// The watchdog state shared by every caller and the timer thread.
pub struct Shared {
    config: WatchdogConfig,
    started: Instant,
    started_at_ms: i64,
    state: Mutex<WatchdogState>,
    /// Milliseconds since `started`, monotonic. Wall-clock steps cannot move
    /// this clock in either direction, so a backwards step cannot suppress an
    /// idle expiry and a forwards step cannot force one.
    last_activity_ms: AtomicU64,
    /// Wall-clock stamp of the latest activity, for the diagnostic only.
    last_activity_wall_ms: AtomicI64,
    activity_count: AtomicU64,
    /// Set exactly once, by whichever path decides the process exit. Every
    /// later expiry, signal dump or exit request observes it and stands down,
    /// so the exit code and the dump stay the first decision's.
    exit_decision: Mutex<Option<i32>>,
    #[cfg_attr(not(test), allow(dead_code))]
    cancellation: Notify,
    /// Plan used to tear down children and sessions on a watchdog exit. `None`
    /// (an unarmed reap scope) leaves the teardown to the cancel/close step.
    reap_plan: Mutex<Option<ReapPlan>>,
    /// Why the timer thread expired the run: 0 = none, 1 = runtime, 2 = idle.
    /// Written after the claim, read by the awaiting command task to rebuild the
    /// [`WatchdogExit`] handed back on the `run` (non-process-exit) path.
    expired_reason: AtomicU64,
    /// The process-exit action the timer thread runs when a budget fires. `None`
    /// (the `run` API) returns the exit to the command task instead of exiting;
    /// production installs [`process_exit_action`].
    exit_action: Mutex<Option<Arc<ExitAction>>>,
}

fn reason_code(reason: WatchdogReason) -> u64 {
    match reason {
        WatchdogReason::MaxRuntime => 1,
        WatchdogReason::MaxIdle => 2,
        WatchdogReason::Signal => 0,
    }
}

impl RuntimeWatchdog {
    pub fn new(config: WatchdogConfig, command: impl Into<String>) -> Arc<Self> {
        let now_ms = Utc::now().timestamp_millis();
        let watchdog = Arc::new(Self(Arc::new(Shared {
            config,
            started: Instant::now(),
            started_at_ms: now_ms,
            state: Mutex::new(WatchdogState::new(command)),
            last_activity_ms: AtomicU64::new(0),
            last_activity_wall_ms: AtomicI64::new(now_ms),
            activity_count: AtomicU64::new(0),
            exit_decision: Mutex::new(None),
            cancellation: Notify::new(),
            reap_plan: Mutex::new(None),
            expired_reason: AtomicU64::new(0),
            exit_action: Mutex::new(None),
        })));
        watchdog.update_state(|state| state.phase = "starting".to_string());
        watchdog
    }
}

impl Shared {
    /// Install the action the timer thread runs on a fired budget. Production
    /// sets [`process_exit_action`]; the `run` API leaves it unset so the exit
    /// is returned to the command task.
    pub fn set_exit_action(&self, action: ExitAction) {
        let mut guard = self
            .exit_action
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = Some(Arc::new(action));
    }

    fn exit_action(&self) -> Option<Arc<ExitAction>> {
        self.exit_action
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Attach the reap plan the exit path uses to tear down the run's children
    /// and sessions.
    pub fn set_reap_plan(&self, plan: Option<ReapPlan>) {
        let mut guard = self
            .reap_plan
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = plan;
    }

    fn reap_plan(&self) -> Option<ReapPlan> {
        self.reap_plan
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Drop the reap scope's plan from the slot after the command finished
    /// normally. `ReapPlan` has no `Drop` (a plan cloned into a signal task can
    /// outlive the scope, so a `Drop` would double-clean or race that clone),
    /// which makes the normal-exit path the only place the per-run scratch
    /// directory can be reclaimed. Non-recursive cleanup: it can only remove an
    /// already-empty directory, never agent output. Called from
    /// [`finish_ok_path`], so a command that errored or exited via a signal
    /// leaves the scratch alone.
    pub fn cleanup_reap_scratch_on_normal_exit(&self) -> usize {
        let mut guard = self
            .reap_plan
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let left_roots = guard.as_mut().map_or(0, |plan| plan.cleanup_owned_roots());
        *guard = None;
        left_roots
    }

    /// Record provider I/O, a tool call, or a file write. This resets only the
    /// idle clock. It never signals cancellation.
    pub fn notify_activity(&self) {
        self.last_activity_ms
            .store(self.monotonic_ms(), Ordering::Relaxed);
        self.last_activity_wall_ms
            .store(Utc::now().timestamp_millis(), Ordering::Relaxed);
        self.activity_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Record that a phase boundary or a session transition happened. This is
    /// progress, so it also resets the idle clock: a phase change (review,
    /// check, next iteration) is the run visibly doing something, and the idle
    /// watchdog must not read it as silence.
    pub fn note_phase(&self, phase: impl Into<String>, iteration: usize) {
        self.set_phase(phase, iteration);
        self.notify_activity();
    }

    /// Record a session id and its state, and treat the transition as
    /// progress: a session that started, settled or was cancelled is a visible
    /// phase of the run, so the idle clock resets with it.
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
        self.notify_activity();
    }

    /// Milliseconds since the watchdog started, from the monotonic clock.
    fn monotonic_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Test-only: force the wall-clock stamp of the last activity, simulating a
    /// system clock step for the diagnostic. Production never needs this; the
    /// idle decision reads the monotonic clock, so this cannot influence it.
    #[cfg(test)]
    fn set_last_activity_wall_ms(&self, millis: i64) {
        self.last_activity_wall_ms.store(millis, Ordering::Relaxed);
    }

    pub fn note_task(&self, task: impl Into<String>) {
        self.update_state(|state| state.task_states.push(task.into()));
        self.notify_activity();
    }

    pub fn set_phase(&self, phase: impl Into<String>, iteration: usize) {
        self.update_state(|state| {
            state.phase = phase.into();
            state.iteration = iteration;
        });
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_held_permits(&self, permits: Vec<String>) {
        self.update_state(|state| state.held_permits = permits);
    }

    pub fn snapshot(&self) -> WatchdogState {
        self.lock_state().clone()
    }

    pub fn dump(&self, reason: WatchdogReason, trigger: impl Into<String>) -> WatchdogDump {
        let runtime_secs = self.started.elapsed().as_secs();
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        let idle_ms = self.monotonic_ms().saturating_sub(last);
        WatchdogDump {
            reason,
            trigger: trigger.into(),
            runtime_secs,
            idle_secs: idle_ms / 1000,
            last_activity: i64::try_from(last)
                .ok()
                .map(|_| self.last_activity_wall_ms.load(Ordering::Relaxed)),
            updated_ms: Utc::now().timestamp_millis(),
            state: self.snapshot(),
        }
    }

    fn update_state(&self, update: impl FnOnce(&mut WatchdogState)) {
        update(&mut self.lock_state());
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, WatchdogState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl RuntimeWatchdog {
    /// Run a future under positive runtime/idle budgets. When both are unset,
    /// this awaits the future directly and cannot be cancelled by activity.
    ///
    /// The budgets are decided on a dedicated OS thread, not on the command's
    /// async task (see [`Self::spawn_timer`]), so a command that blocks its
    /// thread — a std `Mutex` deadlock, a blocking syscall, a sync file call —
    /// still reaches the budget. On this API the fired timer claims the exit,
    /// emits its one dump and hands the claimed [`WatchdogExit`] back to the
    /// awaiting command task; production uses
    /// [`run_command_or_exit_with_reap`], which injects a process-exit action.
    pub async fn run<F, T>(self: &Arc<Self>, command: F) -> Result<T, WatchdogExit>
    where
        F: std::future::Future<Output = T>,
    {
        if !self.config.is_enabled() {
            return Ok(command.await);
        }

        let mut future = Box::pin(command);
        // The timer thread hands the claimed exit here. `notify_one` stores a
        // permit, so a fire that lands before the command task registers its
        // waiter is not lost.
        let fired = Arc::new(tokio::sync::Notify::new());
        let mut timer = self.spawn_timer(Arc::clone(&fired));

        let result = loop {
            tokio::select! {
                biased;
                value = &mut future => break Ok(value),
                _ = fired.notified() => {
                    // A budget fired on the timer thread. If it claimed the
                    // exit, it already emitted the one dump; surface that exit.
                    // If a signal won the claim first, the timer stood down and
                    // the signal task owns the process exit — keep waiting.
                    if let Some(exit) = self.expired_exit() {
                        break Err(exit);
                    }
                }
            }
        };

        timer.stop_and_join();
        result
    }

    /// The expiry the timer thread recorded, if any. [`WatchdogExit`] holds the
    /// heap state, so it is rebuilt from the claim + dump here rather than
    /// moved across the thread boundary.
    fn expired_exit(&self) -> Option<WatchdogExit> {
        let code = self
            .decided_exit_code()
            .filter(|decided| *decided == WATCHDOG_EXIT_CODE)?;
        let reason = self.expired_reason.load(Ordering::Acquire);
        // 0 means "no reason recorded"; 1 = runtime, 2 = idle.
        let reason = match reason {
            1 => WatchdogReason::MaxRuntime,
            2 => WatchdogReason::MaxIdle,
            _ => return None,
        };
        let trigger = reason.as_str();
        let dump = self.dump(reason, trigger);
        Some(WatchdogExit { code, dump })
    }

    /// Spawn the dedicated timer thread and return its handle. The thread wakes
    /// on a bounded slice, re-reads the monotonic activity clock, and claims the
    /// exit the moment a budget elapses. It stops promptly when the handle is
    /// dropped (`stop_and_join`) or when `fired`'s peer already exited.
    fn spawn_timer(self: &Arc<Self>, fired: Arc<tokio::sync::Notify>) -> TimerHandle {
        let control = TimerControl::new();
        let thread_control = Arc::clone(&control);
        let runtime_deadline = self.config.max_runtime.map(|limit| self.started + limit);
        let idle_limit = self.config.max_idle;
        // A clone of the shared state, so the thread owns what it reads and
        // writes. The decision reads only the monotonic activity atomics; it
        // takes the state mutex once, after the claim, for the dump — the same
        // lock and the same short hold `dump` takes on any other path.
        let watchdog = Arc::clone(self);
        let join = std::thread::Builder::new()
            .name("zoder-watchdog".to_string())
            .spawn(move || {
                loop {
                    // Slice so activity resets and the stop flag are observed
                    // without a long uninterruptible sleep.
                    if thread_control.wait(Duration::from_millis(25)) {
                        return;
                    }
                    let reason =
                        if runtime_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            Some(WatchdogReason::MaxRuntime)
                        } else if idle_limit.is_some_and(|limit| {
                            let last = watchdog.last_activity_ms.load(Ordering::Relaxed);
                            let elapsed = watchdog.monotonic_ms().saturating_sub(last);
                            Duration::from_millis(elapsed) >= limit
                        }) {
                            Some(WatchdogReason::MaxIdle)
                        } else {
                            None
                        };
                    if let Some(reason) = reason {
                        if watchdog.try_expire(reason, reason.as_str()).is_some() {
                            // The claim and the single dump happened on this
                            // thread. Publish it to the reaper rendezvous, wake
                            // the waiting command task, and — for the process
                            // exit path — run the injected action (default:
                            // bounded teardown, then process::exit).
                            crate::reaper::notify_watchdog_dumped();
                            watchdog
                                .expired_reason
                                .store(reason_code(reason), Ordering::Release);
                            fired.notify_one();
                            if let Some(action) = watchdog.exit_action() {
                                action(WATCHDOG_EXIT_CODE);
                            }
                        }
                        // Either way the timer is done: a losing expiry (a
                        // signal claimed the exit) stands down.
                        return;
                    }
                }
            });
        match join {
            Ok(join) => TimerHandle {
                control,
                join: Some(join),
            },
            Err(error) => {
                // A thread that could not be spawned means the budgets will
                // never fire: the command runs unbounded, which is the exact
                // failure the watchdog exists to prevent. Say so instead of
                // dropping the failure silently.
                eprintln!(
                    "[zoder] watchdog timer thread could not be spawned ({error}); \
                     runtime/idle budgets are NOT enforced for this run"
                );
                TimerHandle {
                    control,
                    join: None,
                }
            }
        }
    }

    /// Request cancellation after a signal has already been dumped. This is
    /// intentionally separate from `notify_activity`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn request_cancellation(&self) {
        self.cancellation.notify_waiters();
    }

    /// Await cancellation emitted by `request_cancellation`. Used by command
    /// paths that need to unwind rather than terminate the process immediately.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn cancelled(&self) {
        self.cancellation.notified().await;
    }

    /// Return whether the idle budget has elapsed since the latest activity.
    /// The inclusive comparison matters because the bounded timer slices can
    /// wake exactly at the deadline.
    #[allow(dead_code)]
    fn idle_expired(&self) -> bool {
        let Some(limit) = self.config.max_idle else {
            return false;
        };
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        let elapsed = self.monotonic_ms().saturating_sub(last);
        Duration::from_millis(elapsed) >= limit
    }

    /// Atomically claim the watchdog exit and emit its diagnostic, or stand
    /// down if another path already claimed the exit.
    ///
    /// The claim and the dump happen under one logical step: whichever path
    /// claims [`WATCHDOG_EXIT_CODE`] first owns the single dump and the single
    /// return value. A racing signal (`SIGTERM`) that claims a different code
    /// first makes this return `None`, so the caller never emits a second
    /// diagnostic and never returns a second exit.
    fn try_expire(&self, reason: WatchdogReason, trigger: &str) -> Option<WatchdogExit> {
        if !self.claim_exit(WATCHDOG_EXIT_CODE) {
            return None;
        }
        let dump = self.dump(reason, trigger);
        emit_dump(&dump, self.started_at_ms);
        Some(WatchdogExit {
            code: WATCHDOG_EXIT_CODE,
            dump,
        })
    }

    /// Build a diagnostic without claiming or emitting. Used by the SIGUSR1
    /// observer, which dumps state but never exits.
    fn build_dump(&self, reason: WatchdogReason, trigger: &str) -> WatchdogDump {
        self.dump(reason, trigger)
    }

    /// Claim the process exit for `code`, if nothing has claimed it yet.
    /// Returns true only for the first caller: every later expiry or signal
    /// must observe the decision rather than emit a second dump or exit with
    /// a different code.
    pub fn claim_exit(&self, code: i32) -> bool {
        let mut guard = self
            .exit_decision
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if guard.is_some() {
            return false;
        }
        *guard = Some(code);
        true
    }

    /// The code a path already claimed, if any.
    pub fn decided_exit_code(&self) -> Option<i32> {
        *self
            .exit_decision
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// Emit the same JSON line used for stderr and the job ledger. The stderr
/// line is written FIRST and unconditionally, then the ledger append is given
/// a bounded wait ([`LEDGER_WRITE_TIMEOUT`]).
pub fn emit_dump(dump: &WatchdogDump, started_at_ms: i64) {
    emit_dump_to(dump, watchdog_ledger_path(started_at_ms));
}

/// Emit the dump to an explicit ledger path, if any.
///
/// The stderr line is always written first and unconditionally; only the
/// ledger append is optional and bounded. Taking the path as an argument keeps
/// the diagnostic off the process-global environment, so a test (or a second
/// watchdog in the same process) can write to its own file without racing
/// another emitter on `ZODER_WATCHDOG_LEDGER`.
pub fn emit_dump_to(dump: &WatchdogDump, ledger: Option<PathBuf>) {
    use std::io::Write;
    let line = dump.to_json().to_string();
    // The exit is already claimed at this point. A closed or full stderr makes
    // `eprintln!` panic, which would skip teardown and `process::exit`; write
    // explicitly and ignore the error so a broken stderr cannot block the exit.
    let _ = writeln!(std::io::stderr(), "{line}");
    if let Some(path) = ledger {
        append_watchdog_line_bounded(path, line);
    }
}

/// Append `line` to `path`, off the async worker and joined with a bounded
/// wait. A hung filesystem slows the diagnostic exit by at most the timeout
/// and never blocks the caller past it.
fn append_watchdog_line_bounded(path: PathBuf, line: String) {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        append_watchdog_line(&path, &line);
        let _ = sender.send(());
    });
    let _ = receiver.recv_timeout(LEDGER_WRITE_TIMEOUT);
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
/// A test may override it with `ZODER_WATCHDOG_LEDGER`. `Config::home()` always
/// resolves a directory (it falls back rather than failing), so this is total.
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
        .unwrap_or_else(|| zoder_core::Config::home().join("ledger.jsonl"));
    let stamp = started_at_ms.max(0);
    Some(ledger.with_extension(format!("watchdog-{stamp}.jsonl")))
}

static ACTIVE_WATCHDOG: OnceLock<Arc<RuntimeWatchdog>> = OnceLock::new();

/// Test-only replacement slot. It lets a test install a fresh watchdog while
/// the process-global signal task continues to resolve the active instance.
static TEST_WATCHDOG: Mutex<Option<Arc<RuntimeWatchdog>>> = Mutex::new(None);

/// Install the process-global watchdog. `OnceLock::set` succeeds only once per
/// process; a later call returns the rejected `Arc` so a caller can tell the
/// watchdog was not installed instead of losing it silently. Production
/// installs exactly one watchdog (the first loop/review run); tests use
/// `replace_current`, whose `TEST_WATCHDOG` slot is the source of truth.
fn set_current(watchdog: Arc<RuntimeWatchdog>) -> Result<(), Arc<RuntimeWatchdog>> {
    ACTIVE_WATCHDOG.set(watchdog)
}

fn replace_current(watchdog: Arc<RuntimeWatchdog>) -> Option<Arc<RuntimeWatchdog>> {
    let mut guard = TEST_WATCHDOG
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let previous = guard.clone();
    *guard = Some(Arc::clone(&watchdog));
    drop(guard);
    let _ = set_current(watchdog);
    previous
}

/// Resolve the watchdog used by the installed signal observers.
fn active_watchdog() -> Option<Arc<RuntimeWatchdog>> {
    let guard = TEST_WATCHDOG
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(watchdog) = guard.clone() {
        return Some(watchdog);
    }
    ACTIVE_WATCHDOG.get().cloned()
}

/// Restore the watchdog that was active before a nested/test installation.
/// Production installs only one watchdog per process; this is the supported
/// reset point for tests and any future caller that runs commands sequentially.
fn restore_current(previous: Option<Arc<RuntimeWatchdog>>) {
    let mut guard = TEST_WATCHDOG
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *guard = previous;
}

/// Install `watchdog` in the process-global slot for a test, returning the
/// watchdog that was active before so the test can restore it.
#[cfg(test)]
pub fn install_for_test(watchdog: Arc<RuntimeWatchdog>) -> Option<Arc<RuntimeWatchdog>> {
    replace_current(watchdog)
}

/// Restore the process-global watchdog after a test installation.
#[cfg(test)]
pub fn restore_for_test(previous: Option<Arc<RuntimeWatchdog>>) {
    restore_current(previous)
}

/// Run the command and exit the process with the watchdog code when the
/// watchdog fires. The dump is already emitted by `run`; this function first
/// tears down what the run spawned (cancel sessions, reap children, close
/// sessions — the same order the reaper's signal handler uses), bounded, so a
/// watchdog exit does not leave children and sessions behind. A real SIGTERM
/// is handled by the reaper's own handler, which owns the cleanup and the
/// exit; this path only runs for a runtime/idle expiry that claimed the exit
/// itself.
pub async fn run_command_or_exit_with_reap<F, T>(
    config: WatchdogConfig,
    command_name: impl Into<String>,
    reap_plan: Option<ReapPlan>,
    future: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    let watchdog = RuntimeWatchdog::new(config, command_name);
    watchdog.set_reap_plan(reap_plan);
    // The timer thread runs this on a fired budget: bounded teardown of what the
    // run spawned, then `process::exit` with the claimed code. The teardown runs
    // on the timer thread, so it fires even while the command blocks its thread.
    watchdog.set_exit_action(process_exit_action(watchdog.reap_plan()));
    // Mark the SIGTERM dump owed now, at install, so the reaper's own signal
    // handler waits (bounded) for it even when it reaches its gate before this
    // watchdog's signal task has run.
    crate::reaper::note_watchdog_installed();
    let previous = replace_current(Arc::clone(&watchdog));
    install_signal_handlers();
    let result = watchdog.run(future).await;
    match result {
        Ok(value) => finish_ok_path(&watchdog, previous, value).await,
        Err(exit) => {
            // `run` returns `Err` only when the timer thread's action did not
            // exit the process itself (the tests). The claim and the one dump
            // already happened on that thread; tear down the same way and exit
            // with the code the first decision made.
            teardown_after_expiry(&watchdog).await;
            let code = watchdog.decided_exit_code().unwrap_or(exit.code());
            std::process::exit(code);
        }
    }
}

/// The decision an `Ok`-returning command makes when a signal may have already
/// claimed the process exit. Pure so it can be unit-tested without exiting the
/// test process: `Some(code)` means "do not return to `main`; hand off and exit
/// with `code`", `None` means "return the value normally".
///
/// Either side's code wins: the watchdog's claim (`decided`) and the reaper
/// handler's published code (`reaper_code`) are read together, and whichever
/// published a code decides the exit. When both are present the reaper's code
/// is preferred (it mirrors what the reaper's own handler is exiting with).
/// The `decided = None, reaper_code = Some(143)` arm is the reachable race the
/// function's caller documents: a small run with no sessions reaps in
/// microseconds and the command task can hold the only executor thread, so the
/// reaper - not the watchdog - is the one that decided 143. Dropping that code
/// would let the process exit 0 while the reaper's handler is still unwinding.
fn ok_path_exit_decision(decided: Option<i32>, reaper_code: Option<i32>) -> Option<i32> {
    reaper_code.or(decided)
}

/// The `Ok` path of [`run_command_or_exit_with_reap`].
///
/// If a SIGTERM claimed an exit code (143) while the command future was
/// finishing, the command task must not return to `main` and let the runtime
/// drop exit 0 before the signal task reaches `process::exit`. When a code was
/// decided, wait (bounded by [`SIGNAL_HANDOFF_TIMEOUT`]) for the signal task to
/// finish its hand-off, then exit with the decided code.
async fn finish_ok_path<T>(
    watchdog: &RuntimeWatchdog,
    previous: Option<Arc<RuntimeWatchdog>>,
    value: T,
) -> T {
    let decision = ok_path_exit_decision(
        watchdog.decided_exit_code(),
        crate::reaper::signal_exit_code(),
    );
    if let Some(code) = decision {
        // A signal owns the process exit. Restore the slot, give the signal task
        // its bounded hand-off window, then exit with the decided code instead
        // of returning to `main`.
        restore_current(previous);
        let _ = crate::reaper::wait_for_signal_teardown(SIGNAL_HANDOFF_TIMEOUT).await;
        std::process::exit(code);
    }
    // Normal exit: nothing claimed the process exit, so the reap scope's
    // per-run scratch directory is no longer needed. ReapPlan has no Drop
    // (a plan cloned into a signal task can outlive the scope, and a Drop
    // would double-clean or race that clone), so reclaim it here explicitly:
    // `cleanup_owned_roots` is non-recursive and can only ever remove an
    // already-empty directory, never agent output. Without this the scratch
    // directory leaks on EVERY successful run — the loop/review bodies never
    // reach `ReapGuard::finish` because the watchdog opened the plan directly.
    let cleanup_left_roots = watchdog.cleanup_reap_scratch_on_normal_exit();
    crate::reaper::report_cleanup_left_roots(cleanup_left_roots);
    restore_current(previous);
    // The command finished normally, so no diagnostic is owed any more: a
    // SIGTERM that lands after this must not wait for a dump that never comes.
    crate::reaper::clear_watchdog_dump_owed();
    value
}

/// The cleanup every watchdog/signal exit performs: cancel the run's sessions,
/// reap what they left behind, close the sessions. Bounded by
/// [`WATCHDOG_TEARDOWN_BUDGET`] for the reap itself.
async fn teardown_after_expiry(watchdog: &RuntimeWatchdog) {
    let plan = watchdog.reap_plan();
    crate::reaper::watchdog_teardown(plan, &crate::engine_socket_path(), WATCHDOG_TEARDOWN_BUDGET)
        .await;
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
                        // SIGUSR1 never exits: it dumps state only, and only
                        // when no other path has already decided the exit.
                        if watchdog.decided_exit_code().is_none() {
                            let dump = watchdog.build_dump(WatchdogReason::Signal, "SIGUSR1");
                            emit_dump(&dump, watchdog.started_at_ms);
                        }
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
                        match handle_sigterm(&watchdog).await {
                            // The handler claimed the exit and is exiting the
                            // process: stop the loop so no further signal is
                            // handled after the exit was decided.
                            Some(_) => break,
                            // An expiry already claimed the exit and owns the
                            // process exit: stand down and stop. This task
                            // must never reach `process::exit` again.
                            None => break,
                        }
                    }
                }
            }
        }
    });
}

/// SIGTERM hand-off. Claim the exit first, emit the diagnostic, then wait for
/// the process-wide reaper handler's cleanup to finish (bounded by
/// [`SIGNAL_HANDOFF_TIMEOUT`]) before exiting with the established code 143.
///
/// The reaper handler ([`crate::reaper`]) already cancels sessions, reaps what
/// the run spawned and closes the sessions; running a second teardown here
/// would duplicate that work and race the handler's `exit`. The wait is a
/// deterministic hand-off on the reaper's completion signal, not a fixed
/// sleep: the bounded timeout only covers a reaper that never signals.
///
/// Returns `Some(code)` when this task owns the process exit (the caller
/// exits with it), or `None` when the first decision belongs to a path that
/// already claimed the exit (an expiry): this task stands down and must never
/// call `process::exit`, or it would contradict the first-decision invariant
/// and could cut the winner's diagnostic or teardown off mid-write.
async fn handle_sigterm(watchdog: &RuntimeWatchdog) -> Option<i32> {
    let code = handle_sigterm_bounded(watchdog, SIGNAL_HANDOFF_TIMEOUT).await;
    if let Some(code) = code {
        std::process::exit(code);
    }
    None
}

/// The body of [`handle_sigterm`] with the hand-off wait as a parameter, so a
/// test can drive it against a reaper that never signals without waiting the
/// production timeout.
///
/// Returns the code this task should exit with, or `None` when it must stand
/// down entirely: a runtime/idle expiry already claimed the exit, so the first
/// decision owns the dump, the ledger append and the teardown, and this task
/// must neither overwrite the code nor cut that work short.
async fn handle_sigterm_bounded(watchdog: &RuntimeWatchdog, handoff: Duration) -> Option<i32> {
    // If a runtime/idle expiry already claimed the exit, it owns the dump and
    // the process exit. Stand down WITHOUT publishing dump-done: an expiry's
    // dump is a stderr line first and then a bounded ledger append, and the
    // reaper exits as soon as it sees the announcement, so publishing here
    // could truncate that ledger line. The timer thread publishes dump-done
    // itself once `try_expire` has finished; the reaper's own bound covers a
    // timer that never does.
    if !watchdog.claim_exit(SIGTERM_EXIT_CODE) {
        return None;
    }
    // Mark the dump in flight BEFORE writing it, so the reaper's handler (which
    // may clean up and check the flag before this dump lands) knows to wait.
    crate::reaper::begin_watchdog_dump();
    let dump = watchdog.dump(WatchdogReason::Signal, "SIGTERM");
    emit_dump(&dump, watchdog.started_at_ms);
    // Announce the dump so the reaper's handler can exit without truncating it.
    crate::reaper::notify_watchdog_dumped();
    // The reaper's own handler owns the cleanup and the exit; wait (bounded)
    // for it to finish and exit. If no reaper handler is installed (reaping
    // disabled) the wait times out and we exit with the agreed code, so the
    // process never hangs and the code never diverges.
    let reaper_exited = crate::reaper::wait_for_signal_teardown(handoff).await;
    if reaper_exited {
        // The reaper publishes its code and exits; mirror it on the paths where
        // it is still unwinding so a lost race cannot pick a different code.
        return Some(crate::reaper::signal_exit_code().unwrap_or(SIGTERM_EXIT_CODE));
    }
    Some(SIGTERM_EXIT_CODE)
}

/// Test entry point: run the SIGTERM handler body with a short hand-off wait
/// and return the code it would exit with (or `None` when it stands down),
/// instead of exiting the test process.
#[cfg(test)]
// Its only callers are the Linux-only reaper teardown tests, so it is unused
// when the tests are built on other platforms.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) async fn handle_sigterm_bounded_for_test(
    watchdog: &RuntimeWatchdog,
    handoff: Duration,
) -> Option<i32> {
    handle_sigterm_bounded(watchdog, handoff).await
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

/// Return the currently installed watchdog for activity/state instrumentation.
pub(crate) fn current_watchdog() -> Option<Arc<RuntimeWatchdog>> {
    active_watchdog()
}

#[cfg(test)]
mod tests {
    // Tests that hold `slot_lock()` across awaits to serialize access to the
    // process-global watchdog slot and ledger carry a per-function
    // `#[allow(clippy::await_holding_lock)]`, so the lint still catches a test
    // that holds a lock across an await by accident.

    use super::*;

    /// Tests that mutate the process-global watchdog slot or the ledger
    /// environment take this lock, so they cannot interleave with each other
    /// or with a test that emits a dump.
    static TEST_SLOT: Mutex<()> = Mutex::new(());

    fn slot_lock() -> std::sync::MutexGuard<'static, ()> {
        // The guard stays alive for the whole test body, including its
        // awaits, so these global-state tests cannot interleave.
        TEST_SLOT.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Emit a dump to an explicit ledger path. No process-global environment
    /// variable is read or written, so a concurrent test cannot append to the
    /// same file.
    fn write_dump_line(ledger: &Path, dump: &WatchdogDump) {
        let line = dump.to_json().to_string();
        append_watchdog_line_bounded(ledger.to_path_buf(), line);
    }

    #[test]
    fn config_is_off_unless_positive() {
        let config = config_from_sources(None, None, None, Some("0"));
        assert_eq!(config, WatchdogConfig::default());

        // The flag wins over the environment; a positive env value fills a
        // budget the flag left unset; an unparseable env value disables it.
        let config = config_from_sources(Some(3), None, Some("9"), Some("bad"));
        assert_eq!(config.max_runtime, Some(Duration::from_secs(3)));
        assert_eq!(config.max_idle, None);

        let config = config_from_sources(None, Some(9), Some("3"), None);
        assert_eq!(config.max_runtime, Some(Duration::from_secs(3)));
        assert_eq!(config.max_idle, Some(Duration::from_secs(9)));
    }

    #[test]
    fn config_precedence_matrix() {
        // Both unset/zero -> disabled
        let config = config_from_sources(None, None, None, None);
        assert_eq!(config, WatchdogConfig::default());
        assert!(!config.is_enabled());

        let config = config_from_sources(Some(0), Some(0), Some("0"), Some("0"));
        assert_eq!(config, WatchdogConfig::default());
        assert!(!config.is_enabled());

        // Max Runtime Precedence
        // 1. Flag wins over Env
        let config = config_from_sources(Some(10), None, Some("20"), None);
        assert_eq!(config.max_runtime, Some(Duration::from_secs(10)));
        assert_eq!(config.max_idle, None);

        // 2. Env wins if Flag is unset
        let config = config_from_sources(None, None, Some("20"), None);
        assert_eq!(config.max_runtime, Some(Duration::from_secs(20)));
        assert_eq!(config.max_idle, None);

        // 3. Flag wins if Env is invalid/unset
        let config = config_from_sources(Some(10), None, Some("invalid"), None);
        assert_eq!(config.max_runtime, Some(Duration::from_secs(10)));
        assert_eq!(config.max_idle, None);

        // 4. Invalid Env without Flag
        let config = config_from_sources(None, None, Some("invalid"), None);
        assert_eq!(config.max_runtime, None);
        assert_eq!(config.max_idle, None);

        // Max Idle Precedence
        // 1. Flag wins over Env
        let config = config_from_sources(None, Some(10), None, Some("20"));
        assert_eq!(config.max_idle, Some(Duration::from_secs(10)));
        assert_eq!(config.max_runtime, None);

        // 2. Env wins if Flag is unset
        let config = config_from_sources(None, None, None, Some("20"));
        assert_eq!(config.max_idle, Some(Duration::from_secs(20)));
        assert_eq!(config.max_runtime, None);

        // 3. Flag wins if Env is invalid/unset
        let config = config_from_sources(None, Some(10), None, Some("invalid"));
        assert_eq!(config.max_idle, Some(Duration::from_secs(10)));
        assert_eq!(config.max_runtime, None);

        // 4. Invalid Env without Flag
        let config = config_from_sources(None, None, None, Some("invalid"));
        assert_eq!(config.max_idle, None);
        assert_eq!(config.max_runtime, None);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn activity_never_cancels_a_disabled_watchdog() {
        let _slot = slot_lock();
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

    #[test]
    fn a_thread_blocking_command_still_hits_the_runtime_budget() {
        // A command that blocks its OS thread (`std::thread::sleep` inside the
        // future) must still reach the runtime budget. On the old design the
        // timer lived in the same `tokio::select!` as the command, so a blocked
        // thread never polled it and the watchdog could never fire. The timer
        // now runs on its own OS thread and runs the injected exit action there.
        let fired = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let recorded = Arc::clone(&fired);
        let watchdog = RuntimeWatchdog::new(
            WatchdogConfig::new(Some(Duration::from_millis(60)), None),
            "test",
        );
        // Inject an exit action that records the claimed code instead of
        // killing the test process.
        watchdog.set_exit_action(Box::new(move |code| {
            recorded.store(code, Ordering::Release);
        }));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = {
            let watchdog = Arc::clone(&watchdog);
            runtime.spawn(async move {
                // Blocks this worker thread past the budget. `run` cannot return
                // while blocked; the timer thread fires the action instead.
                watchdog
                    .run(async {
                        std::thread::sleep(Duration::from_secs(30));
                    })
                    .await
            })
        };

        // The budget is 60 ms; the action must record the code well before the
        // 30 s blocking sleep could finish.
        let deadline = Instant::now() + Duration::from_secs(5);
        while fired.load(Ordering::Acquire) == 0 {
            assert!(
                Instant::now() < deadline,
                "the thread-blocking command never reached the runtime budget"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fired.load(Ordering::Acquire), WATCHDOG_EXIT_CODE);
        assert_eq!(watchdog.decided_exit_code(), Some(WATCHDOG_EXIT_CODE));
        handle.abort();
    }

    #[test]
    fn ok_path_decision_honours_a_claimed_exit_code() {
        // Defect 5: the `Ok(value)` path must not return to `main` (and exit 0)
        // when a signal already claimed a code. Factor is pure, so test it.
        assert_eq!(ok_path_exit_decision(None, None), None);
        assert_eq!(ok_path_exit_decision(Some(143), None), Some(143));
        // The reaper's published code is preferred when present.
        assert_eq!(ok_path_exit_decision(Some(143), Some(143)), Some(143));
        assert_eq!(ok_path_exit_decision(Some(71), Some(143)), Some(143));
        // The reachable race the doc comment names: the reaper (not the
        // watchdog) decided 143, so the `Ok` path must still exit 143 instead
        // of returning 0.
        assert_eq!(ok_path_exit_decision(None, Some(143)), Some(143));
    }

    #[test]
    fn phase_and_session_transitions_reset_the_idle_clock() {
        // The idle watchdog must not read a phase change or a session
        // transition as silence: both are visible progress, and with a fleet
        // idle window of 600 s a healthy review or a long check command has
        // phases that produce no agent events at all.
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "test");
        assert_eq!(
            watchdog.last_activity_ms.load(Ordering::Relaxed),
            0,
            "a fresh watchdog has no activity recorded"
        );
        assert_eq!(
            watchdog.activity_count.load(Ordering::Relaxed),
            0,
            "a fresh watchdog has recorded no activity"
        );
        // `monotonic_ms()` can legitimately read 0 immediately after
        // construction, so the reset is observed via the activity counter and
        // the wall-clock stamp, not the monotonic value alone.
        watchdog.note_phase("review", 0);
        assert_eq!(
            watchdog.activity_count.load(Ordering::Relaxed),
            1,
            "a phase transition is recorded as activity"
        );
        let phase_wall = watchdog.last_activity_wall_ms.load(Ordering::Relaxed);
        assert!(phase_wall > 0, "a phase stamps the wall clock");
        assert_eq!(watchdog.snapshot().phase, "review");
        assert_eq!(watchdog.snapshot().iteration, 0);

        std::thread::sleep(Duration::from_millis(5));
        watchdog.note_session("session-1", "running");
        assert_eq!(
            watchdog.activity_count.load(Ordering::Relaxed),
            2,
            "a session transition is recorded as activity"
        );
        assert!(
            watchdog.last_activity_wall_ms.load(Ordering::Relaxed) >= phase_wall,
            "a session transition stamps the wall clock forward"
        );
        assert!(
            watchdog.monotonic_ms() > 0,
            "elapsed monotonic time advanced with the activity"
        );
        assert_eq!(
            watchdog.snapshot().session_states,
            vec![("session-1".to_string(), "running".to_string())]
        );

        // The idle decision reads the monotonic clock: after a reset, a fresh
        // watchdog with a short idle budget must NOT be expired, while the
        // same budget without any activity would fire.
        let idle = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(30))),
            "test",
        ));
        assert!(
            !idle.idle_expired(),
            "a fresh watchdog is not idle yet (activity recorded at start)"
        );
        idle.note_phase("review", 0);
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            idle.idle_expired(),
            "with no activity after the reset the idle budget elapses"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn runtime_watchdog_fires_on_a_never_released_permit() {
        let _slot = slot_lock();
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        // An owned guard releases the borrow of `gate`, so the future below
        // can move the whole `Arc` into the command without a borrow conflict.
        let _held = Arc::clone(&gate).lock_owned().await;
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(Some(Duration::from_millis(50)), None),
            "test",
        ));
        let previous = install_for_test(Arc::clone(&watchdog));
        watchdog.note_task("provider permit acquisition");
        watchdog.set_held_permits(vec!["hanzo-single-call".to_string()]);

        let result = watchdog
            .run(async move {
                // Blocks forever: `_held` outside keeps the mutex locked, so
                // this await never returns and the runtime budget must fire.
                let _blocked = gate.lock().await;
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
    #[allow(clippy::await_holding_lock)]
    async fn idle_watchdog_resets_on_activity_and_then_fires() {
        let _slot = slot_lock();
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
    #[allow(clippy::await_holding_lock)]
    async fn idle_timer_restarts_on_activity_inside_every_window() {
        let _slot = slot_lock();
        // 80 ms idle budget. Activity lands at 30/60/90 ms, so no idle window
        // ever elapses; the command ends at 150 ms and must complete. The old
        // shape armed a 60 ms budget and delivered the first reset at 100 ms,
        // which expired the watchdog before the reset could happen.
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(80))),
            "test",
        ));
        let previous = install_for_test(Arc::clone(&watchdog));
        let activity = Arc::clone(&watchdog);
        let reset = tokio::spawn(async move {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                activity.notify_activity();
            }
        });
        let started = Instant::now();
        let result = watchdog
            .run(async {
                tokio::time::sleep(Duration::from_millis(150)).await;
                "completed"
            })
            .await;
        reset.await.unwrap();
        restore_for_test(previous);
        let value = result.expect("activity inside every idle window must prevent an idle expiry");
        assert_eq!(value, "completed");
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "the command must run to completion after the resets"
        );

        // The reset path must also leave a working timer: with no further
        // activity the same budget expires.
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
    #[allow(clippy::await_holding_lock)]
    async fn idle_expiry_fires_when_no_activity_arrives() {
        let _slot = slot_lock();
        let watchdog = RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(40))),
            "test",
        );
        let error = watchdog
            .run(std::future::pending::<()>())
            .await
            .expect_err("an idle window with no activity must expire");
        assert_eq!(error.code(), WATCHDOG_EXIT_CODE);
        assert_eq!(error.dump.reason, WatchdogReason::MaxIdle);
        assert_eq!(error.dump.trigger, "max_idle");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn idle_clock_is_monotonic_across_a_wall_clock_step() {
        let _slot = slot_lock();
        // The idle clock is taken from `Instant`, so the elapsed time cannot
        // be moved by a wall-clock step. With no activity at all, the elapsed
        // window computed from the monotonic clock must equal real time and
        // reach the budget, whichever way the wall clock steps.
        let watchdog = RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(60))),
            "test",
        );
        let started = Instant::now();
        let error = watchdog
            .run(std::future::pending::<()>())
            .await
            .expect_err("the monotonic idle window must still expire");
        assert_eq!(error.dump.reason, WatchdogReason::MaxIdle);
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "the idle window is measured in monotonic time"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the idle window must not wait on wall-clock time"
        );
        // The diagnostic keeps a wall-clock stamp for the last activity.
        assert!(error.dump.last_activity.is_some());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn idle_expiry_ignores_a_backwards_wall_clock_step() {
        let _slot = slot_lock();
        // A backwards wall-clock step must not suppress the idle expiry: the
        // expiry is decided from the monotonic elapsed time, and the wall-clock
        // stamp only feeds the diagnostic. Simulate the step by moving the
        // last-activity wall clock one hour into the PAST (the clock stepped
        // backwards after the activity was recorded) and confirm the idle
        // watchdog still fires at its monotonic budget.
        let watchdog = RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(40))),
            "test",
        );
        watchdog.notify_activity();
        let stepped_back = Utc::now().timestamp_millis() - 3_600_000;
        watchdog.set_last_activity_wall_ms(stepped_back);
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            watchdog.run(std::future::pending::<()>()),
        )
        .await
        .expect("a backwards wall-clock step must not suppress the idle expiry")
        .expect_err("the idle window must still expire");
        assert_eq!(error.dump.reason, WatchdogReason::MaxIdle);
        // The diagnostic still carries the (past-stepped) wall-clock stamp.
        assert_eq!(error.dump.last_activity, Some(stepped_back));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn signal_task_resolves_the_current_watchdog_after_reconfiguration() {
        let _slot = slot_lock();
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
        assert_eq!(second.snapshot().task_states, vec!["current".to_string()]);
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
        let _slot = slot_lock();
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
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "review");
        let dump = watchdog.build_dump(WatchdogReason::Signal, "SIGUSR1");
        // Write to an explicit path: no process-global environment variable is
        // involved, so a concurrent dump cannot land in this file.
        write_dump_line(&ledger, &dump);
        let line = std::fs::read_to_string(&ledger).unwrap();
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(value["trigger"], "SIGUSR1");
    }

    #[cfg(unix)]
    #[test]
    fn ledger_append_is_bounded_and_does_not_block_the_caller() {
        // A FIFO opened for write with NO reader blocks `open()` until a reader
        // appears; an inline write would hang forever. Prove the bounded append
        // returns within LEDGER_WRITE_TIMEOUT plus slack even in that state,
        // which a blocking inline write could not do. (A path under a regular
        // file fails immediately and would pass even with an inline write.)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchdog-fifo");
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path and `mkfifo` only reads
        // it. A failure here (e.g. no FIFO support) fails the test loudly.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let started = Instant::now();
        append_watchdog_line_bounded(path, "{}".to_string());
        let elapsed = started.elapsed();
        assert!(
            elapsed < LEDGER_WRITE_TIMEOUT + Duration::from_secs(1),
            "a blocked append must return within the ledger timeout, got {elapsed:?}"
        );
    }

    #[test]
    fn first_exit_decision_wins() {
        let _slot = slot_lock();
        let watchdog = RuntimeWatchdog::new(WatchdogConfig::default(), "loop");
        assert!(watchdog.decided_exit_code().is_none());
        assert!(
            watchdog.claim_exit(SIGTERM_EXIT_CODE),
            "the first claimant owns the exit"
        );
        assert!(
            !watchdog.claim_exit(WATCHDOG_EXIT_CODE),
            "a late expiry must not change the decided code"
        );
        assert_eq!(watchdog.decided_exit_code(), Some(SIGTERM_EXIT_CODE));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn idle_expiry_after_a_signal_claim_neither_dumps_nor_returns() {
        let _slot = slot_lock();
        // A signal claimed the exit; the idle watchdog expires while the
        // handler owns the process. `run` must not return a second exit (which
        // would emit a second dump and a different code).
        let watchdog = Arc::new(RuntimeWatchdog::new(
            WatchdogConfig::new(None, Some(Duration::from_millis(20))),
            "test",
        ));
        assert!(watchdog.claim_exit(SIGTERM_EXIT_CODE));
        let result = tokio::time::timeout(
            Duration::from_millis(200),
            watchdog.run(std::future::pending::<()>()),
        )
        .await;
        assert!(
            result.is_err(),
            "the losing timer must stand down instead of returning"
        );
        assert_eq!(watchdog.decided_exit_code(), Some(SIGTERM_EXIT_CODE));
    }

    // The reaper identifies a child by its start time read from /proc, which
    // only exists on Linux; elsewhere it cannot identify the pid and skips it,
    // so there is no child teardown to assert.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn watchdog_exit_waits_for_a_spawned_child_to_be_reaped() {
        let _slot = slot_lock();
        // A fake child in the run's workspace directory. The teardown must
        // signal it, bounded; the same cancel/reap the SIGTERM path runs. No
        // engine socket exists here, so only the reap arm of the teardown can
        // act on the child.
        // The workspace must sit INSIDE the temp root but not BE it: a
        // workspace equal to the temp root is refused as shared temp. Put the
        // fake child's dir under a scratch subdirectory of the tempdir and use
        // the tempdir itself as the temp base.
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let socket = dir.path().join("absent.sock");
        // Open the reap scope FIRST: the plan snapshots the processes that
        // already exist, and anything spawned afterwards is this run's to reap.
        let plan = crate::reaper::watchdog_reap_plan(&work, dir.path(), true);
        let script = work.join("fake-child.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 300\n").unwrap();
        let mut child = std::process::Command::new("sh")
            .arg(&script)
            .current_dir(&work)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the fake child");
        let pid = child.id();
        // Let the child reach `exec`: the reaper reads the child's start time
        // from /proc and skips a pid it cannot identify.
        tokio::time::sleep(Duration::from_millis(80)).await;

        let started = Instant::now();
        crate::reaper::watchdog_teardown(plan, &socket, WATCHDOG_TEARDOWN_BUDGET).await;
        assert!(
            started.elapsed() < WATCHDOG_TEARDOWN_BUDGET + Duration::from_secs(2),
            "the teardown is bounded"
        );

        let reaped = child.try_wait().expect("poll the fake child");
        if reaped.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the teardown must signal the fake child (pid {pid})");
        }
    }
}
