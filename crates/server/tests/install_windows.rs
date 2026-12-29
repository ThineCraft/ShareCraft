//! `install-windows prepare` on a real folder: the permissions it sets. These change permissions,
//! so they run only elevated with `SHARECRAFT_ADMIN_TESTS=1` (ruling S1), which GitHub's
//! Windows job sets; anywhere else each prints a skip note and passes.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use server::install_windows::{Names, StatePart, dacl_entries, is_elevated, prepare};

/// Whether this test may change permissions; prints why not when it may not.
fn admin(test: &str) -> bool {
    let asked = std::env::var("SHARECRAFT_ADMIN_TESTS").as_deref() == Ok("1");
    if asked && is_elevated() {
        return true;
    }
    eprintln!("{test}: skipped, needs an elevated process and SHARECRAFT_ADMIN_TESTS=1");
    false
}

/// Names no installed service has, so the test touches nothing real.
fn test_names() -> Names {
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let tag = tag.get(..8).unwrap_or("test");
    Names {
        server: format!("ShareCraftTest{tag}"),
        postgres: format!("ShareCraftTestPg{tag}"),
        scanner: format!("ShareCraftTestScan{tag}"),
    }
}

/// The SID of `NT SERVICE\<name>`, as Windows works it out.
fn service_sid(name: &str) -> String {
    let done = std::process::Command::new("sc.exe")
        .args(["showsid", name])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    text.split_whitespace()
        .find(|word| word.starts_with("S-1-5-80-"))
        .unwrap_or_else(|| panic!("no SID in: {text}"))
        .to_owned()
}

/// The SID of the user this process runs as.
fn current_user_sid() -> String {
    let done = std::process::Command::new("whoami.exe")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    text.trim()
        .rsplit(',')
        .next()
        .map(|sid| sid.trim_matches('"').to_owned())
        .unwrap()
}

/// The access lists of the state folder and its three parts.
fn all_entries(state: &Path) -> Vec<Vec<(String, u32, u8)>> {
    [StatePart::Root]
        .into_iter()
        .chain(StatePart::INSIDE)
        .map(|part| dacl_entries(&part.folder(state)).unwrap())
        .collect()
}

#[test]
fn prepare_makes_parts() {
    if !admin("prepare_makes_parts") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    prepare(&state, &test_names(), true).unwrap();
    for part in [StatePart::Root].into_iter().chain(StatePart::INSIDE) {
        assert!(part.folder(&state).is_dir(), "{part:?}");
    }
    // The steps went to the day's install log.
    let logs: Vec<_> = std::fs::read_dir(state.join("logs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        logs.iter().any(|name| name.starts_with("install-")),
        "{logs:?}"
    );
}

#[test]
fn root_file_private() {
    if !admin("root_file_private") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    // The settings file check knows the installed server's account only.
    let names = Names {
        server: Names::installed().server,
        ..test_names()
    };
    prepare(&state, &names, true).unwrap();
    let file = state.join("sharecraft.env");
    std::fs::write(&file, "SHARECRAFT_TEST=1\n").unwrap();
    server::settings_file::check_private(&file).unwrap();
    // The installing administrator's own account has no entry on the state folder itself.
    let me = current_user_sid();
    let root = dacl_entries(&state).unwrap();
    assert!(root.iter().all(|(sid, ..)| *sid != me), "{root:?}");
}

/// Runs `program` with `args` and checks it succeeded.
fn run(program: &str, args: &[&str]) {
    let done = std::process::Command::new(program)
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "{program} {args:?}: {done:?}");
}

#[test]
fn junction_at_db_refused() {
    if !admin("junction_at_db_refused") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    std::fs::create_dir(&state).unwrap();
    let target = temp.path().join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("kept.txt"), "kept").unwrap();
    let db = state.join("db");
    run(
        "cmd.exe",
        &[
            "/c",
            "mklink",
            "/J",
            db.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
    );
    let before = (
        dacl_entries(&target).unwrap(),
        dacl_entries(&target.join("kept.txt")).unwrap(),
        dacl_entries(&state).unwrap(),
    );
    let error = prepare(&state, &test_names(), true).unwrap_err();
    assert!(error.contains(&db.display().to_string()), "{error}");
    assert!(error.contains("junction"), "{error}");
    let after = (
        dacl_entries(&target).unwrap(),
        dacl_entries(&target.join("kept.txt")).unwrap(),
        dacl_entries(&state).unwrap(),
    );
    assert_eq!(after, before);
    assert!(!state.join("data").exists() && !state.join("logs").exists());
    // The junction goes, not what it leads to.
    std::fs::remove_dir(&db).unwrap();
}

#[test]
fn db_owned_by_users_refused() {
    if !admin("db_owned_by_users_refused") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    let db = state.join("db");
    std::fs::create_dir_all(&db).unwrap();
    run(
        "icacls.exe",
        &[db.to_str().unwrap(), "/setowner", "*S-1-5-32-545"],
    );
    let before = (dacl_entries(&db).unwrap(), dacl_entries(&state).unwrap());
    let error = prepare(&state, &test_names(), true).unwrap_err();
    assert!(error.contains(&db.display().to_string()), "{error}");
    assert!(error.contains("Users"), "{error}");
    let after = (dacl_entries(&db).unwrap(), dacl_entries(&state).unwrap());
    assert_eq!(after, before);
    assert!(!state.join("data").exists() && !state.join("logs").exists());
}

#[test]
fn server_reads_root_files_not_db() {
    if !admin("server_reads_root_files_not_db") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    let names = test_names();
    prepare(&state, &names, true).unwrap();
    let server = service_sid(&names.server);
    let root = dacl_entries(&state).unwrap();
    // Object inherit and no propagation: the files directly in the folder, nothing deeper.
    assert!(
        root.iter()
            .any(|(sid, mask, flags)| *sid == server && *mask == 0x0012_00a9 && *flags == 0x05),
        "{root:?}"
    );
    let db = dacl_entries(&state.join("db")).unwrap();
    assert!(db.iter().all(|(sid, ..)| *sid != server), "{db:?}");
    let postgres = service_sid(&names.postgres);
    assert!(db.iter().any(|(sid, ..)| *sid == postgres), "{db:?}");
}

#[test]
fn final_removes_installer() {
    if !admin("final_removes_installer") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    let names = test_names();
    let me = current_user_sid();
    prepare(&state, &names, true).unwrap();
    let db = dacl_entries(&state.join("db")).unwrap();
    assert!(db.iter().any(|(sid, ..)| *sid == me), "{db:?}");
    // What setup made in db while the installer had access loses it too.
    std::fs::write(state.join("db").join("PG_VERSION"), "18\n").unwrap();
    prepare(&state, &names, false).unwrap();
    for path in [state.join("db"), state.join("db").join("PG_VERSION")] {
        let entries = dacl_entries(&path).unwrap();
        assert!(entries.iter().all(|(sid, ..)| *sid != me), "{entries:?}");
    }
}

#[test]
fn prepare_twice_same() {
    if !admin("prepare_twice_same") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    let names = test_names();
    prepare(&state, &names, true).unwrap();
    let first = all_entries(&state);
    prepare(&state, &names, true).unwrap();
    assert_eq!(all_entries(&state), first);
}
