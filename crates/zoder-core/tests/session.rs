use zoder_core::Session;

#[test]
#[allow(deprecated)] // exercising the bare save() path in a single-process test fixture
fn save_load_latest_and_list() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    let mut a = Session::load_or_new(d, "alpha").unwrap();
    a.push("user", "hello");
    a.push("assistant", "hi");
    a.save(d).unwrap();

    // sleep boundary not needed: bravo saved later gets a >= updated stamp.
    let mut b = Session::load_or_new(d, "bravo").unwrap();
    b.push("user", "second");
    b.save(d).unwrap();

    let reloaded = Session::load_or_new(d, "alpha").unwrap();
    assert_eq!(reloaded.messages.len(), 2);
    assert_eq!(reloaded.messages[0].content, "hello");

    let latest = Session::latest(d).unwrap().unwrap();
    assert!(latest.updated >= reloaded.updated);

    let list = Session::list(d).unwrap();
    assert_eq!(list.len(), 2);
}

#[test]
fn path_like_session_ids_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    // Every id class the validator's docs promise to reject: separators and
    // dot components (traversal), absolute forms, Windows drive-relative
    // prefixes, control characters, and an empty id. All of them are refused
    // by BOTH entry points — the reader and the locked writer.
    let rejected = [
        "",
        ".",
        "..",
        "../../etc/passwd",
        "a/b",
        "/abs",
        "..\\win",
        "C:\\x",
        "C:rel",
        "tab\there",
        "null\0byte",
        "new\nline",
    ];
    for id in rejected {
        let read = Session::load_or_new(d, id);
        assert!(
            read.is_err(),
            "load_or_new must reject the id {id:?}, got Ok"
        );
        let mutate = zoder_core::Session::mutate_locked(d, id, |s| s.push("user", "x"));
        assert!(
            mutate.is_err(),
            "mutate_locked must reject the id {id:?}, got Ok"
        );
    }

    // The dir stays empty: nothing was created for the rejected ids.
    let entries: Vec<_> = std::fs::read_dir(d)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 0);
}

/// An over-long id is refused rather than producing a filename that would
/// exceed `NAME_MAX` once `.json.lock` / temp / quarantine forms are derived
/// from it.
#[test]
fn an_over_long_session_id_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let long = "a".repeat(129);
    assert!(
        Session::load_or_new(d, &long).is_err(),
        "an id past the documented bound must be rejected"
    );
    let at_limit = "a".repeat(128);
    assert!(
        Session::load_or_new(d, &at_limit).is_ok(),
        "an id at the documented bound must be accepted"
    );
}

#[test]
fn safe_session_id_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Persist through the concurrent-safe path: a bare `save()` skips the
    // per-session flock and re-introduces the lost-update race.
    Session::mutate_locked(d, "shared-id", |s| s.push("user", "x")).unwrap();
    let reloaded = Session::load_or_new(d, "shared-id").unwrap();
    assert_eq!(reloaded.messages.len(), 1);
    let name = std::fs::read_dir(d)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().into_string().unwrap())
        .find(|name| name.starts_with("shared-id"))
        .expect("the session file");
    assert!(!name.contains('/'));
}
