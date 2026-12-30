//! `install-windows` on a real computer: the permissions `prepare` sets; the services, event
//! source and firewall rules the other actions make, start and remove. These change the
//! computer, so they run only elevated with `SHARECRAFT_ADMIN_TESTS=1` (ruling S1), which
//! GitHub's Windows job sets; anywhere else each prints a skip note and passes. Every test
//! removes what it made, also when it fails.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use server::install_windows::firewall::{HTTPS_RULE, remove_firewall, set_firewall};
use server::install_windows::tls_files::copy_tls_files;
use server::install_windows::{
    Names, ServicePlan, StatePart, dacl_entries, is_elevated, prepare, read_settings, register,
    register_event_source, scanner_service, start_all, unregister_all,
};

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
fn tls_files_copied_private() {
    if !admin("tls_files_copied_private") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    // The settings file check knows the installed server's account only.
    let names = Names {
        server: Names::installed().server,
        ..test_names()
    };
    prepare(&state, &names, false).unwrap();
    // The administrator keeps the files where only Administrators and SYSTEM may read them.
    let private = temp.path().join("admin");
    std::fs::create_dir(&private).unwrap();
    run(
        "icacls.exe",
        &[
            private.to_str().unwrap(),
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-32-544:(OI)(CI)F",
            "*S-1-5-18:(OI)(CI)F",
        ],
    );
    let (cert, key) = (private.join("cert.pem"), private.join("key.pem"));
    std::fs::write(&cert, "certificate one").unwrap();
    std::fs::write(&key, "key one").unwrap();
    let settings = state.join("sharecraft.env");
    let first = format!(
        "SHARECRAFT_TLS=files\nSHARECRAFT_TLS_CERT='{}'\nSHARECRAFT_TLS_KEY='{}'\n",
        cert.display(),
        key.display()
    );
    std::fs::write(&settings, &first).unwrap();

    let copies = copy_tls_files(&cert, &key, &state, &names).unwrap();
    assert_eq!(copies.folder, state.join("tls"));
    assert_eq!(std::fs::read(&copies.key).unwrap(), b"key one");
    assert_eq!(std::fs::read(&copies.cert).unwrap(), b"certificate one");
    let server = service_sid(&names.server);
    let mut allowed = vec!["S-1-5-18".to_owned(), "S-1-5-32-544".to_owned(), server];
    allowed.sort();
    for path in [&copies.folder, &copies.cert, &copies.key] {
        let mut sids: Vec<String> = dacl_entries(path)
            .unwrap()
            .into_iter()
            .map(|(sid, ..)| sid)
            .collect();
        sids.sort();
        sids.dedup();
        assert_eq!(sids, allowed, "{}", path.display());
    }
    let values = read_settings(&state).unwrap();
    let value = |name| server::settings_file::value_of(&values, name).map(str::to_owned);
    assert_eq!(
        value("SHARECRAFT_TLS_CERT"),
        Some(copies.cert.display().to_string())
    );
    assert_eq!(
        value("SHARECRAFT_TLS_KEY"),
        Some(copies.key.display().to_string())
    );

    // Renewed: new files replace the copies.
    std::fs::write(&key, "key two").unwrap();
    copy_tls_files(&cert, &key, &state, &names).unwrap();
    assert_eq!(std::fs::read(&copies.key).unwrap(), b"key two");

    // A file that cannot be read, or settings without certificate files, change nothing.
    let settled = std::fs::read(&settings).unwrap();
    let error = copy_tls_files(&private.join("missing.pem"), &key, &state, &names).unwrap_err();
    assert!(
        error.contains("cannot read the certificate file"),
        "{error}"
    );
    std::fs::write(&key, "key three").unwrap();
    let error = copy_tls_files(&cert, &private.join("missing.pem"), &state, &names).unwrap_err();
    assert!(error.contains("cannot read the key file"), "{error}");
    assert_eq!(std::fs::read(&copies.key).unwrap(), b"key two");
    assert_eq!(std::fs::read(&settings).unwrap(), settled);
    std::fs::write(&settings, "SHARECRAFT_TLS=acme\n").unwrap();
    let error = copy_tls_files(&cert, &key, &state, &names).unwrap_err();
    assert!(error.contains("do not use certificate files"), "{error}");
    assert_eq!(std::fs::read(&copies.key).unwrap(), b"key two");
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

/// Stops the test's PostgreSQL cluster in `data` if it still runs when dropped, also after a
/// failure, so the temporary folder can go.
struct StopCluster {
    pg_ctl: PathBuf,
    data: PathBuf,
}

impl Drop for StopCluster {
    fn drop(&mut self) {
        if self.data.join("postmaster.pid").exists() {
            let _ = std::process::Command::new(&self.pg_ctl)
                .args(["stop", "-m", "immediate", "-w", "-D"])
                .arg(&self.data)
                .output();
        }
    }
}

// Final review C1 and C2: setup with ShareCraft's own PostgreSQL accepts the state folder
// prepare made (PostgreSQL may only pass through its root, and owns db), and initdb, which runs
// with a restricted token, can read the password file. Then prepare --final as the installer
// runs it. No service is made: the accounts are only named in permissions.
#[test]
fn setup_own_in_prepared_state() {
    if !admin("setup_own_in_prepared_state") {
        return;
    }
    let pg_root = std::env::var_os("PGROOT").expect("PGROOT must name the runner's PostgreSQL");
    let bin = PathBuf::from(pg_root).join("bin");
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    // Setup's checks know the installed services' accounts.
    let installed = Names::installed();
    let names = Names {
        server: installed.server,
        postgres: installed.postgres,
        ..test_names()
    };
    prepare(&state, &names, true).unwrap();
    let db = state.join("db");
    let _stop = StopCluster {
        pg_ctl: bin.join("pg_ctl.exe"),
        data: db.clone(),
    };
    let settings = state.join("sharecraft.env");
    let port = free_port().to_string();
    let done = std::process::Command::new(env!("CARGO_BIN_EXE_sharecraft-server"))
        .arg("setup")
        .arg("--settings")
        .arg(&settings)
        .args(["--database", "own", "--pg-bin"])
        .arg(&bin)
        .arg("--pg-data")
        .arg(&db)
        .arg("--data")
        .arg(state.join("data"))
        .args(["--pg-port", &port, "--no-admin"])
        // As the installer's "this computer only" page gives it (sharecraft.nsi).
        .args(["--public-address", "local"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    // Setup prints no password and no database address.
    assert!(
        done.status.success(),
        "setup failed:\n{}\n{}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(db.join("PG_VERSION").is_file());
    server::settings_file::check_private(&settings).unwrap();
    // The password file went.
    let left: Vec<String> = std::fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".initdb-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    prepare(&state, &names, false).unwrap();
    let me = current_user_sid();
    for path in [db.clone(), db.join("PG_VERSION"), db.join("base")] {
        let entries = dacl_entries(&path).unwrap();
        assert!(entries.iter().all(|(sid, ..)| *sid != me), "{entries:?}");
    }
}

// Final review I3: every install and upgrade runs prepare --final again, which sets the
// permissions of the state folder and what it holds. A junction the server's account made in
// data must not carry them to where it leads.
#[test]
fn rerun_never_follows_a_junction_in_data() {
    if !admin("rerun_never_follows_a_junction_in_data") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("ShareCraft");
    let names = test_names();
    prepare(&state, &names, true).unwrap();
    // A folder elsewhere with permissions of its own: an entry for Users besides what it
    // inherits.
    let target = temp.path().join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("kept.txt"), "kept").unwrap();
    run(
        "icacls.exe",
        &[
            target.to_str().unwrap(),
            "/grant",
            "*S-1-5-32-545:(OI)(CI)R",
        ],
    );
    let link = state.join("data").join("link");
    run(
        "cmd.exe",
        &[
            "/c",
            "mklink",
            "/J",
            link.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
    );
    let before = (
        dacl_entries(&target).unwrap(),
        dacl_entries(&target.join("kept.txt")).unwrap(),
    );
    prepare(&state, &names, false).unwrap();
    prepare(&state, &names, false).unwrap();
    let after = (
        dacl_entries(&target).unwrap(),
        dacl_entries(&target.join("kept.txt")).unwrap(),
    );
    // The junction goes, not what it leads to.
    std::fs::remove_dir(&link).unwrap();
    assert_eq!(after, before, "the permissions went through the junction");
}

/// Runs `program` with `args`: whether it succeeded, and what it printed.
fn output(program: &str, args: &[&str]) -> (bool, String) {
    let done = std::process::Command::new(program)
        .args(args)
        .output()
        .unwrap();
    (
        done.status.success(),
        String::from_utf8_lossy(&done.stdout).into_owned(),
    )
}

/// The folder holding the built `sharecraft-server.exe`, as the program folder.
fn program_folder() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_sharecraft-server"))
        .parent()
        .unwrap()
        .to_owned()
}

/// A port of 127.0.0.1 nothing listens on now.
fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Stops and removes the test's services and event source when dropped, also after a failure.
struct Unregister(Names);

impl Drop for Unregister {
    fn drop(&mut self) {
        if let Err(e) = unregister_all(&self.0) {
            eprintln!("cleaning up: {e}");
        }
    }
}

/// The scanner's service, and a second scanner under the server's name standing in for the
/// server, which would need a database: `start_all` runs them in its order without one.
fn register_two_scanners(names: &Names, scanner_port: u16, server_port: u16) {
    let program = program_folder();
    register(&scanner_service(names, &program, scanner_port), false).unwrap();
    let server = Names {
        scanner: names.server.clone(),
        ..names.clone()
    };
    register(&scanner_service(&server, &program, server_port), true).unwrap();
}

/// The first line of the answer to an ICAP `OPTIONS` on `port`.
fn icap_options(port: u16) -> String {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let url = server::standin_scanner::scanner_url(port);
    write!(
        stream,
        "OPTIONS {url} ICAP/1.0\r\nHost: 127.0.0.1\r\nEncapsulated: null-body=0\r\n\r\n"
    )
    .unwrap();
    let mut answer = Vec::new();
    let mut byte = [0_u8];
    while !answer.ends_with(b"\r\n") && stream.read(&mut byte).unwrap() == 1 {
        answer.extend(byte);
    }
    String::from_utf8_lossy(&answer).trim().to_owned()
}

/// The event source key of `name`, for reg.exe.
fn event_source(name: &str) -> String {
    format!(r"HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\{name}")
}

/// Whether the service `name` is gone, waiting a little for Windows to let it go.
fn service_gone(name: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if !output("sc.exe", &["query", name]).0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn services_start_and_go() {
    if !admin("services_start_and_go") {
        return;
    }
    let names = test_names();
    let _cleanup = Unregister(names.clone());
    let logs = tempfile::tempdir().unwrap();
    let (scanner_port, server_port) = (free_port(), free_port());
    register_two_scanners(&names, scanner_port, server_port);
    register_event_source(&names.server).unwrap();

    start_all(&names, false, logs.path(), Duration::from_secs(120)).unwrap();
    for port in [scanner_port, server_port] {
        let answer = icap_options(port);
        assert!(answer.starts_with("ICAP/1.0 200"), "{port}: {answer}");
    }
    // Running again leaves them running.
    start_all(&names, false, logs.path(), Duration::from_secs(120)).unwrap();

    let (found, config) = output("sc.exe", &["qc", &names.scanner]);
    assert!(found, "{config}");
    assert!(
        config.contains(&format!(r"NT SERVICE\{}", names.scanner)),
        "{config}"
    );
    assert!(config.contains("AUTO_START"), "{config}");
    let (_, flag) = output("sc.exe", &["qfailureflag", &names.scanner]);
    assert!(flag.contains("TRUE"), "{flag}");
    let (_, failure) = output("sc.exe", &["qfailure", &names.scanner]);
    assert!(failure.contains("86400"), "{failure}");
    assert!(failure.contains("60000"), "{failure}");
    let key = format!(r"HKLM\SYSTEM\CurrentControlSet\Services\{}", names.server);
    let (_, preshutdown) = output("reg.exe", &["query", &key, "/v", "PreshutdownTimeout"]);
    assert!(preshutdown.contains("0x7530"), "{preshutdown}");
    let (registered, source) = output(
        "reg.exe",
        &[
            "query",
            &event_source(&names.server),
            "/v",
            "EventMessageFile",
        ],
    );
    assert!(registered, "{source}");
    assert!(source.contains("EventLogMessages.dll"), "{source}");

    unregister_all(&names).unwrap();
    assert!(service_gone(&names.scanner));
    assert!(service_gone(&names.server));
    assert!(!output("reg.exe", &["query", &event_source(&names.server)]).0);
    // A second time finds nothing to do, and is no error.
    unregister_all(&names).unwrap();
}

#[test]
fn server_that_stops_is_named_with_its_log() {
    if !admin("server_that_stops_is_named_with_its_log") {
        return;
    }
    let names = test_names();
    let _cleanup = Unregister(names.clone());
    let logs = tempfile::tempdir().unwrap();
    std::fs::write(logs.path().join("sharecraft-2026-12-29.log"), "x").unwrap();
    // The stand-in server's port is taken, so it stops as soon as it starts.
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let taken = held.local_addr().unwrap().port();
    register_two_scanners(&names, free_port(), taken);
    let error = start_all(&names, false, logs.path(), Duration::from_secs(120)).unwrap_err();
    assert!(error.contains(&names.server), "{error}");
    assert!(error.contains("stopped instead of starting"), "{error}");
    assert!(error.contains("sharecraft-2026-12-29.log"), "{error}");
}

#[test]
fn unregister_all_nothing_registered() {
    if !admin("unregister_all_nothing_registered") {
        return;
    }
    // Names never registered: what uninstalling after a failed install or /SETUP=later finds.
    let names = test_names();
    unregister_all(&names).unwrap();
    for name in [&names.server, &names.scanner, &names.postgres] {
        assert!(service_gone(name), "{name}");
    }
}

#[test]
fn unregister_all_running_service() {
    if !admin("unregister_all_running_service") {
        return;
    }
    let names = test_names();
    let _cleanup = Unregister(names.clone());
    let logs = tempfile::tempdir().unwrap();
    let port = free_port();
    register(&scanner_service(&names, &program_folder(), port), false).unwrap();
    // The scanner alone: start_all runs the scanner, then fails on the server, never made.
    let _ = start_all(&names, false, logs.path(), Duration::from_secs(120));
    let answer = icap_options(port);
    assert!(answer.starts_with("ICAP/1.0 200"), "{answer}");

    unregister_all(&names).unwrap();
    assert!(service_gone(&names.scanner));
    // Stopped, not only marked: its port is free again.
    assert!(
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok(),
        "port {port} is still taken"
    );
}

#[test]
fn unregister_all_twice() {
    if !admin("unregister_all_twice") {
        return;
    }
    let names = test_names();
    let _cleanup = Unregister(names.clone());
    register(
        &scanner_service(&names, &program_folder(), free_port()),
        false,
    )
    .unwrap();
    register_event_source(&names.server).unwrap();
    unregister_all(&names).unwrap();
    assert!(service_gone(&names.scanner));
    assert!(!output("reg.exe", &["query", &event_source(&names.server)]).0);
    // The second finds nothing, and is no error.
    unregister_all(&names).unwrap();
}

/// Removes the test's firewall rules when dropped, also after a failure.
struct RemoveRules(Vec<(String, PathBuf)>);

impl Drop for RemoveRules {
    fn drop(&mut self) {
        for (name, program) in &self.0 {
            let _ = output(
                "netsh.exe",
                &[
                    "advfirewall",
                    "firewall",
                    "delete",
                    "rule",
                    &format!("name={name}"),
                    &format!("program={}", program.display()),
                ],
            );
        }
    }
}

#[test]
fn firewall_rules_made_and_removed() {
    if !admin("firewall_rules_made_and_removed") {
        return;
    }
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_sharecraft-server"));
    let other = PathBuf::from(r"C:\Windows\System32\notepad.exe");
    let _cleanup = RemoveRules(vec![
        (HTTPS_RULE.to_owned(), exe.clone()),
        (HTTPS_RULE.to_owned(), other.clone()),
    ]);
    let values = vec![("SHARECRAFT_TLS".to_owned(), "acme".to_owned())];
    let show = || {
        output(
            "netsh.exe",
            &[
                "advfirewall",
                "firewall",
                "show",
                "rule",
                &format!("name={HTTPS_RULE}"),
                "verbose",
            ],
        )
    };
    // A rule of the same name for another program, which is never ShareCraft's to remove.
    let (added, text) = output(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={HTTPS_RULE}"),
            "dir=in",
            "action=allow",
            "protocol=TCP",
            "localport=9",
            &format!("program={}", other.display()),
        ],
    );
    assert!(added, "{text}");

    // Twice: the second replaces the first rather than adding another.
    set_firewall(&values, &exe).unwrap();
    set_firewall(&values, &exe).unwrap();
    let (found, rules) = show();
    assert!(found, "{rules}");
    let ours = rules
        .split("Rule Name:")
        .filter(|rule| rule.contains(&exe.display().to_string()))
        .count();
    assert_eq!(ours, 1, "{rules}");
    assert!(rules.contains("443,80"), "{rules}");

    remove_firewall(&exe).unwrap();
    let (found, rules) = show();
    assert!(found, "{rules}");
    assert!(!rules.contains(&exe.display().to_string()), "{rules}");
    assert!(rules.contains("notepad.exe"), "{rules}");
    // Nothing of ours left: no error either.
    remove_firewall(&exe).unwrap();
}

/// Removes, when dropped, services made under other programs and an event source by the test,
/// also after a failure.
struct RemoveForeign(Vec<String>, String);

impl Drop for RemoveForeign {
    fn drop(&mut self) {
        for name in &self.0 {
            let _ = output("sc.exe", &["delete", name]);
        }
        let _ = output("reg.exe", &["delete", &event_source(&self.1), "/f"]);
    }
}

#[test]
fn same_named_service_of_another_program_left_alone() {
    if !admin("same_named_service_of_another_program_left_alone") {
        return;
    }
    let names = test_names();
    let _cleanup = RemoveForeign(
        vec![names.server.clone(), names.scanner.clone()],
        names.server.clone(),
    );
    let foreign = |name: &str| ServicePlan {
        name: name.to_owned(),
        display_name: format!("Not ShareCraft ({name})"),
        description: "A test service of another program; never started.".to_owned(),
        command_line: r#""C:\Windows\System32\notepad.exe""#.to_owned(),
        account: format!(r"NT SERVICE\{name}"),
        dependencies: Vec::new(),
    };
    for name in [&names.server, &names.scanner] {
        register(&foreign(name), false).unwrap();
    }
    register_event_source(&names.server).unwrap();

    // register refuses to take it over.
    let error = register(
        &scanner_service(&names, &program_folder(), free_port()),
        false,
    )
    .unwrap_err();
    assert!(error.contains("left alone"), "{error}");
    let (_, config) = output("sc.exe", &["qc", &names.scanner]);
    assert!(config.contains("notepad.exe"), "{config}");

    // unregister_all leaves both services and the event source that goes with them.
    unregister_all(&names).unwrap();
    for name in [&names.server, &names.scanner] {
        let (found, config) = output("sc.exe", &["qc", name]);
        assert!(found && config.contains("notepad.exe"), "{name}: {config}");
    }
    assert!(output("reg.exe", &["query", &event_source(&names.server)]).0);
}
