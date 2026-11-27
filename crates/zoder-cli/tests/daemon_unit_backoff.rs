//! The shipped systemd unit must BACK OFF when the shared daemon yields to a
//! live ephemeral daemon — never crash-loop.
//!
//! 2026-11-27 (CERBERUS): `zoder-daemon.service` restarted 39+ times with
//! "another ZeroClaw process owns the config state at ~/.zoder/data" while a
//! job's `zeroclaw daemon --ephemeral` held the state lock. The daemon now
//! exits `75` (`EX_TEMPFAIL`) in that case (see `zoder_core::state_lock`),
//! and this test pins the half of the fix that lives in the unit file: the
//! status must be declared "retry later" with a growing back-off, so the
//! behaviour cannot regress by editing the unit alone.
//!
//! The assertions read the unit as text on purpose: the file is the shipped
//! artifact, and every property here is a directive systemd parses from it.
//! No `systemd-analyze` is invoked — the CI hosts do not run systemd.
use std::path::PathBuf;

/// The unit as shipped in the repository.
const UNIT: &str = include_str!("../../../packaging/systemd/zoder-daemon.service");

/// The status the daemon exits with when a live ephemeral daemon owns the
/// config state. `EX_TEMPFAIL`.
const EXIT_TEMPFAIL: &str = "75";

/// Strip `#` comments so a directive named only in prose cannot satisfy a
/// test. systemd does not accept inline comments, so removing from the first
/// `#` on a line is exact.
fn directives(body: &str) -> Vec<(String, String)> {
    body.lines()
        .map(|line| match line.find('#') {
            Some(pos) => &line[..pos],
            None => line,
        })
        .filter_map(|line| {
            let line = line.trim();
            let (key, value) = line.split_once('=')?;
            Some((key.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Every value declared for `key`, in order.
fn values(key: &str) -> Vec<String> {
    directives(UNIT)
        .into_iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v)
        .collect()
}

/// The one value declared for `key`, which must be declared exactly once.
fn exactly_one(key: &str) -> String {
    let all = values(key);
    assert_eq!(
        all.len(),
        1,
        "the unit must declare `{key}` exactly once; found {all:?}"
    );
    all.into_iter().next().unwrap()
}

/// The unit declares that the yield status is excluded from the crash path.
#[test]
fn unit_treats_tempfail_as_retry_later_not_a_crash() {
    let prevent = exactly_one("RestartPreventExitStatus");
    let statuses: Vec<&str> = prevent.split_whitespace().collect();
    assert!(
        statuses.contains(&EXIT_TEMPFAIL),
        "RestartPreventExitStatus must name the yield status {EXIT_TEMPFAIL}: {prevent}"
    );
    // The yield must be the ONLY exception: every other non-zero exit is
    // still a crash and must still be surfaced as one.
    assert_eq!(
        statuses,
        vec![EXIT_TEMPFAIL],
        "the tempfail yield must be the only excluded status: {prevent}"
    );
}

/// The unit backs off: the retry delay is stated, and it grows.
#[test]
fn unit_declares_a_growing_restart_backoff() {
    let restart_sec = exactly_one("RestartSec");
    assert!(
        parse_secs(&restart_sec) >= 10,
        "RestartSec must be a real delay, not a tight retry: {restart_sec}"
    );

    // Either systemd's built-in escalation (RestartSteps towards
    // RestartMaxDelaySec) or an explicit bounded wait loop satisfies "a
    // growing back-off". The unit ships the systemd escalation, so the test
    // pins the escalation's two halves and their order.
    let steps = exactly_one("RestartSteps");
    let max_delay = exactly_one("RestartMaxDelaySec");
    let steps: u32 = steps.parse().expect("RestartSteps is a number");
    assert!(steps >= 2, "RestartSteps must actually escalate: {steps}");

    let restart = parse_secs(&restart_sec);
    let max = parse_secs(&max_delay);
    assert!(
        max > restart,
        "RestartMaxDelaySec ({max_delay}) must exceed RestartSec ({restart_sec}) \
         for the delay to grow"
    );
}

/// The retries are not capped into a `start-limit-hit` failure: a daemon that
/// yields for minutes must keep retrying (slowly) instead of parking.
#[test]
fn unit_does_not_park_the_service_in_start_limit() {
    let interval = exactly_one("StartLimitIntervalSec");
    let interval = parse_secs(&interval);
    assert_eq!(
        interval, 0,
        "a yield is not a crash: StartLimitIntervalSec=0 disables the rate \
         limit that would otherwise fail the unit after a few retries"
    );
    // With no rate limit, a burst count is meaningless (and systemd rejects
    // it): the unit must not declare one.
    assert!(
        values("StartLimitBurst").is_empty(),
        "StartLimitBurst must not be set when StartLimitIntervalSec=0"
    );
}

/// The unit still restarts on any other failure and still starts on boot.
#[test]
fn unit_keeps_normal_crash_restart_and_enablement() {
    assert_eq!(exactly_one("Restart"), "always");
    assert_eq!(exactly_one("Type"), "simple");
    let wanted = exactly_one("WantedBy");
    assert_eq!(wanted, "multi-user.target");
    let exec = exactly_one("ExecStart");
    assert!(
        exec.contains("daemon"),
        "ExecStart must run the daemon: {exec}"
    );
    assert!(
        !exec.contains("--ephemeral"),
        "the service daemon is NOT ephemeral: it must outlive jobs: {exec}"
    );
}

/// Parse a systemd time span (`15s`, `5min`, `300`, `0`) into seconds.
fn parse_secs(raw: &str) -> u64 {
    let raw = raw.trim();
    let (num, mult) = if let Some(n) = raw.strip_suffix("min") {
        (n, 60)
    } else if let Some(n) = raw.strip_suffix('s') {
        (n, 1)
    } else if let Some(n) = raw.strip_suffix('h') {
        (n, 3600)
    } else {
        (raw, 1)
    };
    num.trim()
        .parse::<u64>()
        .unwrap_or_else(|_| panic!("not a time span: {raw:?}"))
        * mult
}

/// The unit file exists where the packaging tree puts it, so a later move
/// cannot leave this test reading a stale copy.
#[test]
fn unit_lives_in_the_packaging_tree() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("packaging/systemd/zoder-daemon.service");
    assert!(
        path.exists(),
        "the shipped unit must exist at {}",
        path.display()
    );
}
