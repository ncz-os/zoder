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

    // An id with path separators is refused outright: no file is created,
    // and nothing is written outside the sessions dir.
    let rejected = Session::load_or_new(d, "../../etc/passwd");
    assert!(rejected.is_err(), "a path-like session id must be rejected");
    let rejected = Session::load_or_new(d, "a/b");
    assert!(rejected.is_err(), "an id with a separator must be rejected");
    let rejected = Session::load_or_new(d, "");
    assert!(rejected.is_err(), "an empty session id must be rejected");

    // The dir stays empty: nothing was created for the rejected ids.
    let entries: Vec<_> = std::fs::read_dir(d)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 0);
}

#[test]
fn safe_session_id_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let mut s = Session::load_or_new(d, "shared-id").unwrap();
    s.push("user", "x");
    s.save(d).unwrap();
    let reloaded = Session::load_or_new(d, "shared-id").unwrap();
    assert_eq!(reloaded.messages.len(), 1);
    let name = std::fs::read_dir(d)
        .unwrap()
        .filter_map(|e| e.ok())
        .next()
        .expect("one file")
        .file_name()
        .into_string()
        .unwrap();
    assert!(!name.contains('/'));
}
