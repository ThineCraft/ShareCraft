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
use server::setup::{DatabaseChoice, HttpsMode, PublicAddress, SetupArgs, run_setup};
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
