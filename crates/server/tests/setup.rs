//! `sharecraft-server setup` with an existing database: each test makes its own throwaway role
//! and database on `TEST_DATABASE_URL`'s server and drops both at the end. The passwords here
//! are made up for these tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::str::FromStr;

use server::settings_file::{check_private, parse_values, value_of};
use server::setup::own_postgres::{OwnPostgres, free_port, random_password};
use server::setup::{
    DatabaseChoice, HttpsMode, PublicAddress, SCANNER_PORT, ScannerPort, SetupArgs, run_setup,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Executor, PgPool};
use tempfile::TempDir;

/// The throwaway role's password, where the test server lets a role be made: every character
/// a URL needs encoded.
const DB_PASSWORD: &str = "d@b:p/w %#x y";
/// The first administrator's password.
const ADMIN_PASSWORD: &str = "admin-pw-for-setup-tests";

/// A database of its own, and a role of its own where the test server allows one (else the
/// test server's own account), dropped when this is.
struct Scratch {
    server: PgConnectOptions,
    host: String,
    port: u16,
    role: String,
    /// The role's password. Never shown, not even by a failing assertion.
    password: String,
    /// Whether the role was made here, and so is dropped here.
    own_role: bool,
    database: String,
}

impl Scratch {
    async fn new() -> Scratch {
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("TEST_DATABASE_URL must be set: database tests are never skipped");
        let server = PgConnectOptions::from_str(&url).expect("TEST_DATABASE_URL is not a URL");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let id = id.get(..12).unwrap();
        let database = format!("setup_db_{id}");
        let admin = pool(&server).await;
        let made = admin
            .execute(sqlx::AssertSqlSafe(format!(
                "create role setup_role_{id} login password '{DB_PASSWORD}'"
            )))
            .await;
        let (role, password, own_role) = match made {
            Ok(_) => (format!("setup_role_{id}"), DB_PASSWORD.to_owned(), true),
            // Without CREATEROLE the test server's own account stands in.
            Err(error)
                if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("42501") =>
            {
                let parsed = reqwest::Url::parse(&url).expect("TEST_DATABASE_URL is not a URL");
                (
                    server.get_username().to_owned(),
                    percent_decode(parsed.password().unwrap_or_default()),
                    false,
                )
            }
            Err(error) => panic!("cannot create a throwaway role on the test server: {error}"),
        };
        admin
            .execute(sqlx::AssertSqlSafe(format!(
                "create database {database} owner {role}"
            )))
            .await
            .expect("cannot create a throwaway database on the test server");
        admin.close().await;
        Scratch {
            host: server.get_host().to_owned(),
            port: server.get_port(),
            server,
            role,
            password,
            own_role,
            database,
        }
    }

    /// A connection to the throwaway database as the test server's own account.
    async fn pool(&self) -> PgPool {
        pool(&self.server.clone().database(&self.database)).await
    }

    /// Setup's options for this database, with the settings file `settings`.
    fn args(&self, settings: &Path) -> SetupArgs {
        SetupArgs {
            settings: Some(settings.to_owned()),
            database: Some(DatabaseChoice::Existing),
            db_host: Some(self.host.clone()),
            db_port: Some(self.port),
            db_name: Some(self.database.clone()),
            db_user: Some(self.role.clone()),
            ..SetupArgs::default()
        }
    }
}

/// `text` with its `%XX` escapes decoded.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let hex = text
            .get(at + 1..at + 3)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let server = self.server.clone();
        let database = self.database.clone();
        let role = self.own_role.then(|| self.role.clone());
        // A runtime of its own: this may run inside a test's runtime, or while it unwinds.
        let dropped = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let admin = pool(&server).await;
                admin
                    .execute(sqlx::AssertSqlSafe(format!(
                        "drop database if exists {database} with (force)"
                    )))
                    .await
                    .unwrap();
                if let Some(role) = role {
                    admin
                        .execute(sqlx::AssertSqlSafe(format!("drop role if exists {role}")))
                        .await
                        .unwrap();
                }
                admin.close().await;
            });
        })
        .join();
        if dropped.is_err() && !std::thread::panicking() {
            panic!("cannot drop the throwaway database and role");
        }
    }
}

async fn pool(options: &PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .expect("cannot connect to the test server")
}

/// A folder only its owner, the system and administrators can open, as the installers leave
/// the settings folder, and the settings file's path in it.
fn settings_folder() -> (TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let folder = parent.path().join("ShareCraft");
    std::fs::create_dir(&folder).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    {
        let user = format!("*{}:(OI)(CI)F", current_user_sid());
        let done = std::process::Command::new("icacls")
            .arg(&folder)
            .args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                &user,
            ])
            .output()
            .unwrap();
        assert!(done.status.success(), "icacls failed: {done:?}");
    }
    let path = folder.join("sharecraft.env");
    (parent, path)
}

#[cfg(windows)]
fn current_user_sid() -> String {
    let done = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let line = String::from_utf8_lossy(&done.stdout);
    let sid = line.trim().rsplit(',').next().unwrap().trim_matches('"');
    assert!(sid.starts_with("S-1-"), "no identifier in whoami's answer");
    sid.to_owned()
}

/// The settings file's values.
fn values(path: &Path) -> Vec<(String, String)> {
    parse_values(path, &std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The line of the settings file that sets `name`.
fn line_of(path: &Path, name: &str) -> String {
    let prefix = format!("{name}=");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .find(|line| line.starts_with(&prefix))
        .map(str::to_owned)
        .unwrap_or_default()
}

/// A first setup of `scratch`'s database, local only, with an administrator.
async fn first_setup(scratch: &Scratch, path: &Path, data: &Path) -> String {
    let args = SetupArgs {
        public_address: Some(PublicAddress::Local),
        data: Some(data.display().to_string()),
        admin_email: Some("a@example.com".into()),
        ..scratch.args(path)
    };
    let input = format!("{}\n{ADMIN_PASSWORD}\n", scratch.password);
    match run_setup(args, &mut input.as_bytes(), false).await {
        Ok(summary) => summary,
        Err(error) => panic!("setup failed: {error}"),
    }
}

#[tokio::test]
async fn first_setup_existing_database() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    let data = tempfile::tempdir().unwrap();
    let summary = first_setup(&scratch, &path, data.path()).await;

    // The summary: the address, the settings file, the database, the files; nothing secret.
    assert!(scratch.password.is_empty() || !summary.contains(&scratch.password));
    assert!(!summary.contains(ADMIN_PASSWORD));
    assert!(!summary.contains("postgres"), "the database URL is shown");
    let lines: Vec<&str> = summary.lines().collect();
    assert_eq!(lines[0], "ShareCraft is set up.");
    assert_eq!(lines[1], "Open: http://127.0.0.1:8787");
    assert_eq!(
        lines[2],
        format!(
            "Settings: {}   (change one with: sharecraft-server setup --<option> …)",
            path.display()
        )
    );
    assert_eq!(
        lines[3],
        format!(
            "Database: {}:{}/{}",
            scratch.host, scratch.port, scratch.database
        )
    );
    assert_eq!(lines[4], format!("Files: {}", data.path().display()));
    assert_eq!(lines.len(), 5);

    // The settings file holds the database, and reads back to the same connection.
    let written = values(&path);
    let url = value_of(&written, "DATABASE_URL").expect("no DATABASE_URL written");
    let options = PgConnectOptions::from_str(url).unwrap();
    assert_eq!(options.get_username(), scratch.role);
    assert_eq!(options.get_database(), Some(scratch.database.as_str()));
    assert_eq!(
        value_of(&written, "SHARECRAFT_DATA"),
        Some(data.path().display().to_string().as_str())
    );
    assert_eq!(value_of(&written, "SHARECRAFT_PUBLIC_URL"), None);
    // That password is the only one that opens it: the written URL connects.
    let connected = PgPoolOptions::new().max_connections(1).connect(url).await;
    assert!(
        connected.is_ok(),
        "the written DATABASE_URL does not connect"
    );
    connected.unwrap().close().await;

    // The migrations ran, and the administrator exists.
    let db = scratch.pool().await;
    let admin: (bool, String) =
        sqlx::query_as("select is_admin, name from users where email = 'a@example.com'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(admin.0);
    db.close().await;
}

#[tokio::test]
async fn refuses_a_foreign_database() {
    let scratch = Scratch::new().await;
    let db = scratch.pool().await;
    db.execute("create table invoices (id int)").await.unwrap();
    db.close().await;
    let (_folder, path) = settings_folder();
    let args = SetupArgs {
        public_address: Some(PublicAddress::Local),
        no_admin: true,
        ..scratch.args(&path)
    };
    let input = format!("{}\n", scratch.password);
    let error = run_setup(args, &mut input.as_bytes(), false)
        .await
        .unwrap_err();
    assert!(error.contains("invoices"), "{error}");
    assert!(!path.exists(), "the settings file was written");
}

#[tokio::test]
async fn rerun_changes_only_what_is_asked() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    let data = tempfile::tempdir().unwrap();
    first_setup(&scratch, &path, data.path()).await;
    let before = line_of(&path, "DATABASE_URL");
    // A line setup does not know survives too.
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("# a note\nSHARECRAFT_HSTS_SECONDS=600\n");
    server::settings_file::write(&path, &text).unwrap();

    let args = SetupArgs {
        settings: Some(path.clone()),
        https: Some(HttpsMode::Acme),
        public_address: Some(PublicAddress::Url("https://share.example.com".into())),
        ..SetupArgs::default()
    };
    // No input at all: no password and no administrator may be asked for.
    let summary = match run_setup(args, &mut &b""[..], false).await {
        Ok(summary) => summary,
        Err(error) => panic!("second setup failed: {error}"),
    };
    assert!(
        summary.contains("Open: https://share.example.com"),
        "{summary}"
    );
    assert_eq!(line_of(&path, "DATABASE_URL"), before);
    assert!(!before.is_empty());
    let written = values(&path);
    assert_eq!(value_of(&written, "SHARECRAFT_TLS"), Some("acme"));
    assert_eq!(
        value_of(&written, "SHARECRAFT_PUBLIC_URL"),
        Some("https://share.example.com")
    );
    assert_eq!(value_of(&written, "SHARECRAFT_HSTS_SECONDS"), Some("600"));
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("# a note\n")
    );

    // Database options are for the first setup only.
    let args = SetupArgs {
        db_host: Some("elsewhere.example.com".into()),
        ..SetupArgs {
            settings: Some(path.clone()),
            ..SetupArgs::default()
        }
    };
    let error = run_setup(args, &mut &b""[..], false).await.unwrap_err();
    assert!(error.contains("first setup"), "{error}");
}

#[tokio::test]
async fn proxies_remote_listens_on_all() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    let args = SetupArgs {
        public_address: Some(PublicAddress::Url("https://share.example.com".into())),
        proxies: Some("10.0.0.4".into()),
        no_admin: true,
        ..scratch.args(&path)
    };
    let input = format!("{}\n", scratch.password);
    if let Err(error) = run_setup(args, &mut input.as_bytes(), false).await {
        panic!("setup failed: {error}");
    }
    let written = values(&path);
    assert_eq!(value_of(&written, "SHARECRAFT_ADDR"), Some("0.0.0.0:8787"));
    assert_eq!(
        value_of(&written, "SHARECRAFT_TRUSTED_PROXIES"),
        Some("10.0.0.4")
    );
    // HTTPS with a proxy is a setting the server refuses: setup refuses it before writing.
    let args = SetupArgs {
        settings: Some(path.clone()),
        https: Some(HttpsMode::Acme),
        ..SetupArgs::default()
    };
    let before = std::fs::read_to_string(&path).unwrap();
    let error = run_setup(args, &mut &b""[..], false).await.unwrap_err();
    assert!(error.contains("SHARECRAFT_TRUSTED_PROXIES"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
}

#[tokio::test]
async fn written_file_is_private() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    let data = tempfile::tempdir().unwrap();
    first_setup(&scratch, &path, data.path()).await;
    check_private(&path).unwrap();
}

// A settings folder others can read is refused before the database is touched, and nothing is
// written (ruling P5: setup checks, the installer narrows).
#[cfg(windows)]
#[tokio::test]
async fn refuses_a_folder_others_can_read() {
    let (_folder, path) = settings_folder();
    let folder = path.parent().unwrap();
    let done = std::process::Command::new("icacls")
        .arg(folder)
        .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
        .output()
        .unwrap();
    assert!(done.status.success(), "icacls failed: {done:?}");
    let args = SetupArgs {
        settings: Some(path.clone()),
        database: Some(DatabaseChoice::Existing),
        // Never reached: the folder is checked first.
        db_host: Some("db.invalid".into()),
        db_name: Some("share".into()),
        db_user: Some("app".into()),
        public_address: Some(PublicAddress::Local),
        no_admin: true,
        ..SetupArgs::default()
    };
    let error = run_setup(args, &mut &b"made-up-password\n"[..], false)
        .await
        .unwrap_err();
    assert!(error.contains("can be read by"), "{error}");
    assert!(!path.exists());
    // A folder not made yet is judged by the folder it would be made in.
    let deeper = folder.join("not-yet").join("sharecraft.env");
    let args = SetupArgs {
        settings: Some(deeper.clone()),
        database: Some(DatabaseChoice::Existing),
        db_host: Some("db.invalid".into()),
        db_name: Some("share".into()),
        db_user: Some("app".into()),
        public_address: Some(PublicAddress::Local),
        no_admin: true,
        ..SetupArgs::default()
    };
    let error = run_setup(args, &mut &b"made-up-password\n"[..], false)
        .await
        .unwrap_err();
    assert!(error.contains("can be read by"), "{error}");
    assert!(!deeper.exists());
}

// --- --check-only ----

/// How many tables `scratch`'s `public` schema holds.
async fn table_count(scratch: &Scratch) -> i64 {
    let db = scratch.pool().await;
    let count = sqlx::query_scalar("select count(*) from pg_tables where schemaname = 'public'")
        .fetch_one(&db)
        .await
        .unwrap();
    db.close().await;
    count
}

/// Runs a check with `args` and `input`; its error.
async fn refused(args: SetupArgs, input: &str) -> String {
    match run_setup(args, &mut input.as_bytes(), false).await {
        Ok(answer) => panic!("the check passed: {answer}"),
        Err(error) => error,
    }
}

// As the installer's database page asks: no address and no administrator yet.
#[tokio::test]
async fn check_only_existing_writes_nothing() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    let args = SetupArgs {
        check_only: true,
        ..scratch.args(&path)
    };
    let input = format!("{}\n", scratch.password);
    let answer = run_setup(args, &mut input.as_bytes(), false).await;
    assert_eq!(answer.as_deref(), Ok("ok"));
    assert!(!path.exists(), "the settings file was written");
    assert_eq!(table_count(&scratch).await, 0);

    // With everything answered, the database's password is read first.
    let args = SetupArgs {
        check_only: true,
        public_address: Some(PublicAddress::Local),
        admin_email: Some("a@example.com".into()),
        scanner_port: Some(ScannerPort::Port(1350)),
        ..scratch.args(&path)
    };
    let input = format!("{}\n{ADMIN_PASSWORD}\n", scratch.password);
    let answer = run_setup(args, &mut input.as_bytes(), false).await;
    assert_eq!(answer.as_deref(), Ok("ok"));
    assert!(!path.exists(), "the settings file was written");
    assert_eq!(table_count(&scratch).await, 0);
}

#[tokio::test]
async fn check_only_refuses_a_foreign_database() {
    let scratch = Scratch::new().await;
    let db = scratch.pool().await;
    db.execute("create table invoices (id int)").await.unwrap();
    db.close().await;
    let (_folder, path) = settings_folder();
    let args = SetupArgs {
        check_only: true,
        ..scratch.args(&path)
    };
    let error = refused(args, &format!("{}\n", scratch.password)).await;
    assert!(error.contains("invoices"), "{error}");
}

#[tokio::test]
async fn check_only_wrong_password() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    let args = SetupArgs {
        check_only: true,
        ..scratch.args(&path)
    };
    let error = refused(args, "not-the-password-at-all\n").await;
    let place = format!("{}:{}/{}", scratch.host, scratch.port, scratch.database);
    assert!(error.contains(&place), "{error}");
    assert!(!error.contains("not-the-password-at-all"));
    assert!(!path.exists());
}

// As the installer's administrator page asks: no database named.
#[tokio::test]
async fn check_only_admin_password_checked() {
    let (_folder, path) = settings_folder();
    let args = SetupArgs {
        settings: Some(path.clone()),
        check_only: true,
        admin_email: Some("a@b.example".into()),
        ..SetupArgs::default()
    };
    let error = refused(args.clone(), "abc\n").await;
    assert!(
        error.contains("the password must be between 10 and 256 characters"),
        "{error}"
    );
    let input = format!("{ADMIN_PASSWORD}\n");
    let answer = run_setup(args.clone(), &mut input.as_bytes(), false).await;
    assert_eq!(answer.as_deref(), Ok("ok"));
    let args = SetupArgs {
        admin_email: Some("not an address".into()),
        ..args
    };
    let error = refused(args, &input).await;
    assert!(error.contains("not a valid email address"), "{error}");
    assert!(!path.exists());
}

#[tokio::test]
async fn check_only_own_names_missing_initdb() {
    let (_folder, path) = settings_folder();
    let folder = path.parent().unwrap();
    let empty = folder.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let args = SetupArgs {
        settings: Some(path.clone()),
        check_only: true,
        database: Some(DatabaseChoice::Own),
        pg_bin: Some(empty),
        pg_data: Some(folder.join("db")),
        ..SetupArgs::default()
    };
    let error = refused(args, "").await;
    assert!(error.contains("initdb"), "{error}");
    assert!(!folder.join("db").exists());
}

#[tokio::test]
async fn check_only_own_makes_no_cluster() {
    let Some(bin) = test_pg_bin() else { return };
    let (_folder, path) = settings_folder();
    let folder = path.parent().unwrap();
    let args = SetupArgs {
        settings: Some(path.clone()),
        check_only: true,
        database: Some(DatabaseChoice::Own),
        pg_bin: Some(bin),
        pg_data: Some(folder.join("db")),
        ..SetupArgs::default()
    };
    let answer = run_setup(args.clone(), &mut &b""[..], false).await;
    assert_eq!(answer.as_deref(), Ok("ok"));
    assert!(!folder.join("db").exists());
    assert!(!path.exists());
    // A folder that holds something is refused, as a real setup refuses it.
    std::fs::create_dir(folder.join("db")).unwrap();
    std::fs::write(folder.join("db").join("keep.txt"), "x").unwrap();
    let error = refused(args, "").await;
    assert!(error.contains("is not empty"), "{error}");
}

// A settings folder that is there must be private; one not made yet is the installer's to make.
#[cfg(windows)]
#[tokio::test]
async fn check_only_judges_only_a_folder_that_is_there() {
    let (_folder, path) = settings_folder();
    let folder = path.parent().unwrap();
    let done = std::process::Command::new("icacls")
        .arg(folder)
        .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
        .output()
        .unwrap();
    assert!(done.status.success(), "icacls failed: {done:?}");
    let args = SetupArgs {
        settings: Some(path.clone()),
        check_only: true,
        ..SetupArgs::default()
    };
    let error = refused(args, "").await;
    assert!(error.contains("can be read by"), "{error}");
    let args = SetupArgs {
        settings: Some(folder.join("not-yet").join("sharecraft.env")),
        check_only: true,
        ..SetupArgs::default()
    };
    let answer = run_setup(args, &mut &b""[..], false).await;
    assert_eq!(answer.as_deref(), Ok("ok"));
    assert!(!folder.join("not-yet").exists());
}

// --- --scanner-port ----

/// The `scanner_url` setting and how many `setting.changed` events name it.
async fn scanner_setting(scratch: &Scratch) -> (String, i64) {
    let db = scratch.pool().await;
    let url = sqlx::query_scalar("select value #>> '{}' from settings where key = 'scanner_url'")
        .fetch_one(&db)
        .await
        .unwrap();
    let events = sqlx::query_scalar(
        "select count(*) from events where kind = 'setting.changed' \
         and detail ->> 'key' = 'scanner_url' and actor is null",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    db.close().await;
    (url, events)
}

async fn scanner_setup(scratch: &Scratch, path: &Path, port: ScannerPort) {
    let args = SetupArgs {
        public_address: Some(PublicAddress::Local),
        no_admin: true,
        scanner_port: Some(port),
        ..scratch.args(path)
    };
    let input = format!("{}\n", scratch.password);
    if let Err(error) = run_setup(args, &mut input.as_bytes(), false).await {
        panic!("setup failed: {error}");
    }
}

#[tokio::test]
async fn scanner_port_written_and_set_once() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    scanner_setup(&scratch, &path, ScannerPort::Port(1350)).await;
    assert_eq!(value_of(&values(&path), SCANNER_PORT), Some("1350"));
    let expected = ("icap://127.0.0.1:1350/scan".to_owned(), 1);
    assert_eq!(scanner_setting(&scratch).await, expected);

    // Again with the same port: no database option now, and nothing new recorded.
    let args = SetupArgs {
        settings: Some(path.clone()),
        scanner_port: Some(ScannerPort::Port(1350)),
        ..SetupArgs::default()
    };
    if let Err(error) = run_setup(args, &mut &b""[..], false).await {
        panic!("second setup failed: {error}");
    }
    assert_eq!(scanner_setting(&scratch).await, expected);
}

#[tokio::test]
async fn scanner_port_auto_skips_taken() {
    let scratch = Scratch::new().await;
    let (_folder, path) = settings_folder();
    // Held here, or by whatever else holds it already.
    let _held = std::net::TcpListener::bind(("127.0.0.1", 1344));
    scanner_setup(&scratch, &path, ScannerPort::Auto).await;
    let port: u16 = value_of(&values(&path), SCANNER_PORT)
        .unwrap()
        .parse()
        .unwrap();
    assert!((1345..=1354).contains(&port), "{port}");
    assert_eq!(
        scanner_setting(&scratch).await.0,
        format!("icap://127.0.0.1:{port}/scan")
    );
}

// --- ShareCraft's own PostgreSQL (--database own) ---------------------------------------------
//
// These need a PostgreSQL bin folder (initdb, pg_ctl) in TEST_PG_BIN and are skipped with a note
// without one. Each cluster lives in a temporary folder and is stopped by the test, also when it
// fails.

/// The PostgreSQL bin folder `TEST_PG_BIN` names, or `None` with a note.
fn test_pg_bin() -> Option<PathBuf> {
    match std::env::var_os("TEST_PG_BIN") {
        Some(bin) if !bin.is_empty() => Some(PathBuf::from(bin)),
        _ => {
            eprintln!("skipped: TEST_PG_BIN does not name a PostgreSQL bin folder");
            None
        }
    }
}

/// Stops the cluster when dropped, whatever the test did, so none outlives it.
struct StopCluster(OwnPostgres);

impl Drop for StopCluster {
    fn drop(&mut self) {
        let _ = self.0.stop();
    }
}

/// A first setup with ShareCraft's own PostgreSQL in `pg_data`, local only, with an
/// administrator; the summary.
async fn own_first_setup(bin: &Path, path: &Path, pg_data: &Path, port: Option<u16>) -> String {
    let files = path.parent().unwrap().join("files");
    let args = SetupArgs {
        settings: Some(path.to_owned()),
        database: Some(DatabaseChoice::Own),
        pg_bin: Some(bin.to_owned()),
        pg_data: Some(pg_data.to_owned()),
        pg_port: port,
        public_address: Some(PublicAddress::Local),
        data: Some(files.display().to_string()),
        admin_email: Some("a@example.com".into()),
        ..SetupArgs::default()
    };
    let input = format!("{ADMIN_PASSWORD}\n");
    match run_setup(args, &mut input.as_bytes(), false).await {
        Ok(summary) => summary,
        Err(error) => panic!("setup with its own database failed: {error}"),
    }
}

/// The lines of a PostgreSQL configuration file that are not blank or comments.
fn active_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn own_cluster_first_setup() {
    let Some(bin) = test_pg_bin() else { return };
    let (_folder, path) = settings_folder();
    let pg_data = path.parent().unwrap().join("db");
    let stop = StopCluster(OwnPostgres {
        bin: bin.clone(),
        data: pg_data.clone(),
        port: 0,
    });
    let summary = own_first_setup(&bin, &path, &pg_data, None).await;
    assert!(!summary.contains(ADMIN_PASSWORD));
    assert!(!summary.contains("postgres:"), "the database URL is shown");
    assert!(
        summary.contains(&format!(
            "Database: ShareCraft's own PostgreSQL in {}",
            pg_data.display()
        )),
        "{summary}"
    );

    // Stopped afterwards.
    assert!(
        !stop.0.is_running().unwrap(),
        "the cluster was left running"
    );

    // Only this computer, and a password for everyone.
    let conf = active_lines(&pg_data.join("postgresql.conf"));
    assert_eq!(
        conf.iter()
            .rfind(|line| line.starts_with("listen_addresses")),
        Some(&"listen_addresses = '127.0.0.1'".to_owned())
    );
    let hba = active_lines(&pg_data.join("pg_hba.conf"));
    assert!(!hba.is_empty());
    for line in &hba {
        assert!(line.ends_with("scram-sha-256"), "{line}");
    }

    // The settings file names the database on 127.0.0.1 and where the cluster is.
    let written = values(&path);
    let url = value_of(&written, "DATABASE_URL").expect("no DATABASE_URL written");
    let options = PgConnectOptions::from_str(url).unwrap();
    assert_eq!(options.get_host(), "127.0.0.1");
    assert!(options.get_port() >= 55432);
    assert_eq!(options.get_username(), "sharecraft");
    assert_eq!(options.get_database(), Some("sharecraft"));
    assert_eq!(
        value_of(&written, "SHARECRAFT_PG_DATA"),
        Some(
            std::path::absolute(&pg_data)
                .unwrap()
                .display()
                .to_string()
                .as_str()
        )
    );
    assert_eq!(
        value_of(&written, "SHARECRAFT_PG_BIN"),
        Some(
            std::path::absolute(&bin)
                .unwrap()
                .display()
                .to_string()
                .as_str()
        )
    );
    assert!(conf.contains(&format!("port = {}", options.get_port())));

    // Started again: the database belongs to sharecraft, migrated, with the administrator.
    let cluster = OwnPostgres {
        port: options.get_port(),
        ..stop.0.clone()
    };
    let running = cluster.start().unwrap();
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .expect("the written DATABASE_URL does not connect");
    let owner: String = sqlx::query_scalar(
        "select pg_get_userbyid(datdba)::text from pg_database where datname = current_database()",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(owner, "sharecraft");
    let admin: bool =
        sqlx::query_scalar("select is_admin from users where email = 'a@example.com'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(admin);
    // Not a superuser: ShareCraft's role owns its database and nothing more.
    let superuser: bool =
        sqlx::query_scalar("select rolsuper from pg_roles where rolname = current_user")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!superuser);
    db.close().await;
    running.stop().unwrap();
}

#[tokio::test]
async fn own_cluster_rerun_keeps_cluster() {
    let Some(bin) = test_pg_bin() else { return };
    let (_folder, path) = settings_folder();
    let pg_data = path.parent().unwrap().join("db");
    let port = free_port(56100).unwrap();
    let stop = StopCluster(OwnPostgres {
        bin: bin.clone(),
        data: pg_data.clone(),
        port,
    });
    own_first_setup(&bin, &path, &pg_data, Some(port)).await;
    let before = line_of(&path, "DATABASE_URL");
    let made = std::fs::metadata(pg_data.join("PG_VERSION"))
        .unwrap()
        .modified()
        .unwrap();

    let args = SetupArgs {
        settings: Some(path.clone()),
        https: Some(HttpsMode::Files),
        public_address: Some(PublicAddress::Url("https://share.example.com".into())),
        tls_cert: Some("cert.pem".into()),
        tls_key: Some("key.pem".into()),
        ..SetupArgs::default()
    };
    // No input: no password and no administrator may be asked for.
    if let Err(error) = run_setup(args, &mut &b""[..], false).await {
        panic!("second setup failed: {error}");
    }
    assert_eq!(line_of(&path, "DATABASE_URL"), before);
    assert_eq!(value_of(&values(&path), "SHARECRAFT_TLS"), Some("files"));
    // initdb did not run again: the same cluster, still holding the administrator.
    assert_eq!(
        std::fs::metadata(pg_data.join("PG_VERSION"))
            .unwrap()
            .modified()
            .unwrap(),
        made
    );
    assert!(
        !stop.0.is_running().unwrap(),
        "the cluster was left running"
    );

    // A cluster already running (as its service would run it) is used and left running.
    let running = stop.0.start().unwrap();
    let args = SetupArgs {
        settings: Some(path.clone()),
        live_editors: Some("gridcraft".into()),
        ..SetupArgs::default()
    };
    if let Err(error) = run_setup(args, &mut &b""[..], false).await {
        panic!("third setup failed: {error}");
    }
    assert!(
        stop.0.is_running().unwrap(),
        "setup stopped a cluster it did not start"
    );
    let url = value_of(&values(&path), "DATABASE_URL").unwrap().to_owned();
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let admins: i64 = sqlx::query_scalar("select count(*) from users where is_admin")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(admins, 1);
    db.close().await;
    running.stop().unwrap();

    // The cluster's options are for the first setup only.
    let args = SetupArgs {
        settings: Some(path.clone()),
        pg_data: Some(pg_data.clone()),
        ..SetupArgs::default()
    };
    let error = run_setup(args, &mut &b""[..], false).await.unwrap_err();
    assert!(error.contains("first setup"), "{error}");
}

#[tokio::test]
async fn initdb_password_never_on_command_line() {
    let Some(bin) = test_pg_bin() else { return };
    let (_folder, path) = settings_folder();
    let parent = path.parent().unwrap().to_owned();
    let password = random_password().unwrap();
    let listing = |folder: &Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    // initdb refuses a folder that holds something: the password file goes all the same.
    let refused = OwnPostgres {
        bin: bin.clone(),
        data: parent.join("busy"),
        port: free_port(56200).unwrap(),
    };
    std::fs::create_dir(&refused.data).unwrap();
    std::fs::write(refused.data.join("keep.txt"), "not PostgreSQL's").unwrap();
    let error = refused.init(&password).unwrap_err();
    assert!(error.contains("initdb"), "{error}");
    assert!(!error.contains(&password));
    assert_eq!(listing(&parent), vec!["busy".to_owned()]);
    assert_eq!(listing(&refused.data), vec!["keep.txt".to_owned()]);

    // Made: no password file is left, and no file of the cluster holds the password.
    let cluster = OwnPostgres {
        bin,
        data: parent.join("db"),
        port: refused.port,
    };
    let _stop = StopCluster(cluster.clone());
    cluster.init(&password).unwrap();
    assert_eq!(listing(&parent), vec!["busy".to_owned(), "db".to_owned()]);
    let mut folders = vec![cluster.data.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                let bytes = std::fs::read(entry.path()).unwrap();
                assert!(
                    !bytes
                        .windows(password.len())
                        .any(|w| w == password.as_bytes()),
                    "{} holds the superuser password",
                    entry.path().display()
                );
            }
        }
    }
    // A second init leaves a made cluster alone.
    cluster.init("another-password").unwrap();

    // The superuser signs in with that password, by SCRAM, on 127.0.0.1 only.
    let running = cluster.start().unwrap();
    let superuser = PgConnectOptions::new()
        .host("127.0.0.1")
        .port(cluster.port)
        .username("postgres")
        .password(&password)
        .database("postgres");
    let db = pool(&superuser).await;
    let listen: String = sqlx::query_scalar("select current_setting('listen_addresses')")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(listen, "127.0.0.1");
    db.close().await;
    let wrong = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(superuser.password("not-the-password"))
        .await;
    assert!(wrong.is_err(), "a wrong password was let in");
    running.stop().unwrap();
}

// On Windows the password file's folder must be private: one others can read is refused before
// anything is written (ruling P5).
#[cfg(windows)]
#[test]
fn initdb_refuses_a_folder_others_can_read() {
    let Some(bin) = test_pg_bin() else { return };
    let (_folder, path) = settings_folder();
    let parent = path.parent().unwrap().to_owned();
    let done = std::process::Command::new("icacls")
        .arg(&parent)
        .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
        .output()
        .unwrap();
    assert!(done.status.success(), "icacls failed: {done:?}");
    let cluster = OwnPostgres {
        bin,
        data: parent.join("db"),
        port: 1,
    };
    let error = cluster.init("made-up-superuser-pw").unwrap_err();
    assert!(error.contains("can be read by"), "{error}");
    let left: Vec<_> = std::fs::read_dir(&parent).unwrap().collect();
    assert!(left.iter().all(|entry| {
        let name = entry.as_ref().unwrap().file_name();
        !name.to_string_lossy().starts_with(".initdb")
    }));
}

#[test]
fn random_password_is_32_alnum() {
    let one = random_password().unwrap();
    assert_eq!(one.chars().count(), 32);
    assert!(
        one.chars().all(|c| c.is_ascii_alphanumeric()),
        "not letters and digits"
    );
    assert_ne!(one, random_password().unwrap());
}
