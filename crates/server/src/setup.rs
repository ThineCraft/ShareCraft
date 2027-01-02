//! `sharecraft-server setup`: makes or changes an install's settings file, readies the
//! database and creates the first administrator, for the Windows and Linux installers and for
//! people at a terminal (design 4.2).
//!
//! The first setup needs a database. With `--database existing` it connects with the details
//! given and checks the database is PostgreSQL 15 or later, empty or already ShareCraft's, and
//! that the account may create tables; nothing is written otherwise. With `--database own` it
//! makes ShareCraft's own private PostgreSQL cluster from the programs in `--pg-bin` (see
//! [`own_postgres`]), with the role and database `sharecraft` and a random password that only
//! `DATABASE_URL` holds; the file also names the cluster (`SHARECRAFT_PG_BIN`,
//! `SHARECRAFT_PG_DATA`). Setup starts the cluster while it works and stops it afterwards
//! unless it was running already: after setup, its service (or `OwnPostgres::start`) runs it. Run again on an install,
//! it changes only the settings it is asked to and keeps every other line of the file.
//!
//! Passwords come only on standard input, one per line (the database's first, then the
//! administrator's), or typed without echo at a terminal (D564); never as options. No message
//! shows a password or the database URL.
//!
//! With `--check-only` setup checks the answers given and answers `ok`, writing no file, making
//! no cluster and running no migration: the installer's pages ask this before moving on. An
//! address or an administrator not given is not asked for; with no database named (and none in
//! the settings file) no database is looked at; and a settings folder not made yet is not
//! judged, as the installer makes and narrows it before the real setup.

pub mod own_postgres;

use std::io::{BufRead, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use records::{AccountError, DatabaseFacts, Db, NewUser};

use crate::cli::{read_secret, shown_argument};
use crate::config::{Config, DatabaseUrl};
use crate::settings_file::{self, SettingsFileError, value_of};
use crate::standin_scanner::{SCANNER_PORTS, first_free_scanner_port, scanner_url};
use own_postgres::{OwnPostgres, Running};

/// The oldest PostgreSQL `setup` accepts, as `server_version_num` (ruling P8).
pub const MIN_POSTGRES_VERSION_NUM: i32 = 150_000;

/// How to call `setup`.
pub const SETUP_USAGE: &str = "usage: sharecraft-server setup [--settings <file>] \
     [--database own|existing] [--db-host <host>] [--db-port <port>] [--db-name <name>] \
     [--db-user <account>] [--db-tls] [--pg-bin <folder>] [--pg-data <folder>] \
     [--pg-port <port>] [--public-address <https://…>|local] \
     [--https off|acme|files] [--acme-email <email>] [--tls-cert <file>] [--tls-key <file>] \
     [--proxies <list>] [--listen <address>] [--live-editors <list>] [--data <folder>] \
     [--admin-email <email>] [--admin-name <name>] [--no-admin] \
     [--scanner-port auto|<port>] [--check-only]\n\
     --check-only checks the answers given, changes nothing and prints ok.\n\
     --scanner-port sets ShareCraft's scanner to the stand-in on that port of this computer \
     (auto: the first free one from 1344 to 1354).\n\
     Passwords come on standard input, one per line, or are asked for at a terminal.\n\
     With --database own on Windows, --pg-bin defaults to pgsql\\bin in this program's \
     folder, and --pg-data to the db folder of the system's settings folder \
     (C:\\ProgramData\\ShareCraft\\db), whatever --settings names; elsewhere both are required.\n\
     On Windows, a first setup without --data puts the files in the data folder of the system's \
     settings folder (C:\\ProgramData\\ShareCraft\\data), whatever --settings names.\n\
     --https acme or files without --listen listens on 0.0.0.0:443.";

/// The database port when `--db-port` is not given.
const DEFAULT_DB_PORT: u16 = 5432;
/// The first administrator's name when `--admin-name` is not given.
const DEFAULT_ADMIN_NAME: &str = "Administrator";
/// Where the server listens behind a proxy on another machine (D585).
const PROXIED_ADDR: &str = "0.0.0.0:8787";

const DATABASE_URL: &str = "DATABASE_URL";
const ADDR: &str = "SHARECRAFT_ADDR";
const DATA: &str = "SHARECRAFT_DATA";
const PUBLIC_URL: &str = "SHARECRAFT_PUBLIC_URL";
const PROXIES: &str = "SHARECRAFT_TRUSTED_PROXIES";
const LIVE_EDITORS: &str = "SHARECRAFT_LIVE_EDITORS";
pub(crate) const TLS: &str = "SHARECRAFT_TLS";
const ACME_EMAIL: &str = "SHARECRAFT_ACME_EMAIL";
const ACME_DIRECTORY: &str = "SHARECRAFT_ACME_DIRECTORY";
pub(crate) const TLS_CERT: &str = "SHARECRAFT_TLS_CERT";
pub(crate) const TLS_KEY: &str = "SHARECRAFT_TLS_KEY";
const REDIRECT_ADDR: &str = "SHARECRAFT_REDIRECT_ADDR";
/// The PostgreSQL programs of ShareCraft's own database; only setup and the service read it.
pub const PG_BIN: &str = "SHARECRAFT_PG_BIN";
/// The folder of ShareCraft's own database; only setup and the service read it.
pub const PG_DATA: &str = "SHARECRAFT_PG_DATA";
/// The port of the stand-in scanner; only setup and the installer read it.
pub const SCANNER_PORT: &str = "SHARECRAFT_SCANNER_PORT";
/// The role and the database of ShareCraft's own PostgreSQL.
const OWN_NAME: &str = "sharecraft";

/// Which database ShareCraft uses (`--database`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseChoice {
    /// ShareCraft's own PostgreSQL, made by setup.
    Own,
    /// A PostgreSQL server that is already there.
    Existing,
}

/// Where people reach ShareCraft (`--public-address`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicAddress {
    /// This computer only: no public address, proxies or HTTPS.
    Local,
    /// An `https://` address.
    Url(String),
}

/// `--https`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpsMode {
    Off,
    Acme,
    Files,
}

/// `--scanner-port`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScannerPort {
    /// The first free one of [`SCANNER_PORTS`].
    Auto,
    Port(u16),
}

/// The options of `setup`, one field per option; `None` (or `false`) when not given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupArgs {
    /// `--settings`; the system's settings file when not given.
    pub settings: Option<PathBuf>,
    pub database: Option<DatabaseChoice>,
    pub db_host: Option<String>,
    pub db_port: Option<u16>,
    pub db_name: Option<String>,
    pub db_user: Option<String>,
    pub db_tls: bool,
    /// `--pg-bin`: the PostgreSQL programs that make and run ShareCraft's own database.
    pub pg_bin: Option<PathBuf>,
    /// `--pg-data`: where ShareCraft's own database is made.
    pub pg_data: Option<PathBuf>,
    /// `--pg-port`: the port ShareCraft's own database listens on (at 127.0.0.1).
    pub pg_port: Option<u16>,
    pub public_address: Option<PublicAddress>,
    pub https: Option<HttpsMode>,
    pub acme_email: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub proxies: Option<String>,
    pub listen: Option<String>,
    pub live_editors: Option<String>,
    pub data: Option<String>,
    pub admin_email: Option<String>,
    pub admin_name: Option<String>,
    pub no_admin: bool,
    /// `--scanner-port`: the stand-in scanner to use.
    pub scanner_port: Option<ScannerPort>,
    /// `--check-only`: check the answers and change nothing.
    pub check_only: bool,
}

impl SetupArgs {
    /// Whether any option of the first setup's database is given.
    fn names_a_database(&self) -> bool {
        self.database.is_some() || self.names_existing() || self.names_own()
    }

    /// Whether any option of an existing database (`--db-…`) is given.
    fn names_existing(&self) -> bool {
        self.db_host.is_some()
            || self.db_port.is_some()
            || self.db_name.is_some()
            || self.db_user.is_some()
            || self.db_tls
    }

    /// Whether any option of ShareCraft's own database (`--pg-…`) is given.
    fn names_own(&self) -> bool {
        self.pg_bin.is_some() || self.pg_data.is_some() || self.pg_port.is_some()
    }
}

/// What [`check_database`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DatabaseCheck {
    /// No tables at all in `public`, and the account may create them.
    Empty,
    /// ShareCraft's (it has `_sqlx_migrations`), and the account may create tables.
    ShareCraft,
    /// Someone else's: the tables found.
    NotEmpty(Vec<String>),
    /// The account may not create tables in `public`.
    CannotCreate,
    /// The server is older than [`MIN_POSTGRES_VERSION_NUM`]: its `server_version_num`.
    TooOld(i32),
}

/// The settings file of an install: `C:\ProgramData\ShareCraft\sharecraft.env` on Windows,
/// `/etc/sharecraft/sharecraft.env` elsewhere.
#[must_use]
pub fn default_settings_path() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("ProgramData")
            .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
            .join("ShareCraft")
            .join("sharecraft.env")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/sharecraft/sharecraft.env")
    }
}

/// Reads the arguments that follow `setup`.
///
/// # Errors
/// A message naming the option when one is unknown, repeated, has no value or a value it does
/// not take, or names a password (passwords come on standard input).
pub fn parse_setup(args: &[String]) -> Result<SetupArgs, String> {
    let mut out = SetupArgs::default();
    let mut seen: Vec<&str> = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let option = arg.as_str();
        if option.contains("password") || option.contains("passwd") {
            // The option itself is not repeated: `--db-password=…` would show the password.
            return Err(
                "passwords are not given as options: they come on standard input, one \
                        per line, or are asked for at a terminal"
                    .to_owned(),
            );
        }
        // Only an option already taken can be here twice, so it is safe to name.
        if seen.contains(&option) {
            return Err(format!("{option} is given twice\n{SETUP_USAGE}"));
        }
        seen.push(option);
        match option {
            "--db-tls" => {
                out.db_tls = true;
                continue;
            }
            "--no-admin" => {
                out.no_admin = true;
                continue;
            }
            "--check-only" => {
                out.check_only = true;
                continue;
            }
            "--settings" | "--database" | "--db-host" | "--db-port" | "--db-name" | "--db-user"
            | "--public-address" | "--https" | "--acme-email" | "--tls-cert" | "--tls-key"
            | "--proxies" | "--listen" | "--live-editors" | "--data" | "--admin-email"
            | "--admin-name" | "--pg-bin" | "--pg-data" | "--pg-port" | "--scanner-port" => {}
            // What is not an option may be a password given by mistake: see `shown_argument`.
            _ if option.contains('=') => {
                return Err(format!(
                    "unknown option (give an option and its value as two arguments, and \
                     passwords only on standard input)\n{SETUP_USAGE}"
                ));
            }
            _ => {
                let shown = shown_argument(option);
                return Err(format!("unknown option{shown}\n{SETUP_USAGE}"));
            }
        }
        let value = args
            .next()
            .ok_or_else(|| format!("{option} needs a value\n{SETUP_USAGE}"))?
            .clone();
        let may_be_empty = matches!(option, "--proxies" | "--live-editors");
        if value.trim().is_empty() && !may_be_empty {
            return Err(format!("{option} needs a value\n{SETUP_USAGE}"));
        }
        match option {
            "--settings" => out.settings = Some(PathBuf::from(value)),
            "--database" => out.database = Some(parse_choice(&value)?),
            "--db-host" => out.db_host = Some(checked_host(value)?),
            "--db-port" => out.db_port = Some(parse_port(option, &value)?),
            "--pg-bin" => out.pg_bin = Some(PathBuf::from(value)),
            "--pg-data" => out.pg_data = Some(PathBuf::from(value)),
            "--pg-port" => out.pg_port = Some(parse_port(option, &value)?),
            "--db-name" => out.db_name = Some(value),
            "--db-user" => out.db_user = Some(value),
            "--public-address" => out.public_address = Some(parse_public(&value)?),
            "--https" => out.https = Some(parse_https(&value)?),
            "--acme-email" => out.acme_email = Some(value),
            "--tls-cert" => out.tls_cert = Some(value),
            "--tls-key" => out.tls_key = Some(value),
            "--proxies" => out.proxies = Some(value),
            "--listen" => out.listen = Some(value),
            "--live-editors" => out.live_editors = Some(value),
            "--data" => out.data = Some(value),
            "--admin-email" => out.admin_email = Some(value),
            "--scanner-port" => out.scanner_port = Some(parse_scanner_port(&value)?),
            _ => out.admin_name = Some(value),
        }
    }
    if out.no_admin && (out.admin_email.is_some() || out.admin_name.is_some()) {
        return Err("--no-admin cannot be given with --admin-email or --admin-name".to_owned());
    }
    Ok(out)
}

fn parse_choice(value: &str) -> Result<DatabaseChoice, String> {
    match value.trim() {
        "own" => Ok(DatabaseChoice::Own),
        "existing" => Ok(DatabaseChoice::Existing),
        other => Err(format!("--database {other:?} is not own or existing")),
    }
}

fn parse_port(option: &str, value: &str) -> Result<u16, String> {
    match value.trim().parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("{option} {value:?} is not a port number")),
    }
}

fn parse_scanner_port(value: &str) -> Result<ScannerPort, String> {
    match value.trim() {
        "auto" => Ok(ScannerPort::Auto),
        port => parse_port("--scanner-port", port).map(ScannerPort::Port),
    }
}

fn parse_public(value: &str) -> Result<PublicAddress, String> {
    let value = value.trim();
    if value == "local" {
        return Ok(PublicAddress::Local);
    }
    match value.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("https://") => {
            Ok(PublicAddress::Url(value.to_owned()))
        }
        _ => Err(format!(
            "--public-address {value:?} is not an https:// address or local"
        )),
    }
}

fn parse_https(value: &str) -> Result<HttpsMode, String> {
    match value.trim() {
        "off" => Ok(HttpsMode::Off),
        "acme" => Ok(HttpsMode::Acme),
        "files" => Ok(HttpsMode::Files),
        other => Err(format!("--https {other:?} is not off, acme or files")),
    }
}

/// `host` trimmed, if it is a host name or address and nothing more.
fn checked_host(host: String) -> Result<String, String> {
    let trimmed = host.trim();
    let good = !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_:[]%".contains(c));
    if good {
        Ok(trimmed.to_owned())
    } else {
        Err(format!(
            "--db-host {trimmed:?} is not a host name or address"
        ))
    }
}

/// The URL of database `name` on `host`:`port` for `user` with `password`, every part
/// percent-encoded so that any character survives; with `tls`, `sslmode=require`.
#[must_use]
pub fn database_url(
    host: &str,
    port: u16,
    name: &str,
    user: &str,
    password: &str,
    tls: bool,
) -> DatabaseUrl {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let credentials = if password.is_empty() {
        encode(user)
    } else {
        format!("{}:{}", encode(user), encode(password))
    };
    let ssl = if tls { "?sslmode=require" } else { "" };
    DatabaseUrl::new(format!(
        "postgres://{credentials}@{host}:{port}/{}{ssl}",
        encode(name)
    ))
}

/// `text` with every byte but letters, digits and `-._~` percent-encoded.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `text` with its `%XX` escapes decoded (invalid UTF-8 replaced).
fn decode(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        let escaped = after
            .get(..2)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (byte, escaped) {
            (b'%', Some(value)) => {
                out.push(value);
                rest = after.get(2..).unwrap_or_default();
            }
            _ => {
                out.push(byte);
                rest = after;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Connects to the database at `url` and judges whether ShareCraft may use it.
///
/// # Errors
/// When it cannot be reached or looked at. The message holds no password or URL.
pub async fn check_database(url: &DatabaseUrl) -> Result<DatabaseCheck, String> {
    let db = Db::connect(url.expose())
        .await
        .map_err(|e| format!("cannot connect to the database: {e}"))?;
    check(&db).await
}

async fn check(db: &Db) -> Result<DatabaseCheck, String> {
    let facts = db
        .facts()
        .await
        .map_err(|e| format!("cannot look at the database: {e}"))?;
    Ok(judge(&facts))
}

/// What `facts` say about using the database.
fn judge(facts: &DatabaseFacts) -> DatabaseCheck {
    if facts.version_num < MIN_POSTGRES_VERSION_NUM {
        DatabaseCheck::TooOld(facts.version_num)
    } else if facts.tables.iter().any(|table| table == "_sqlx_migrations") {
        if facts.can_create {
            DatabaseCheck::ShareCraft
        } else {
            DatabaseCheck::CannotCreate
        }
    } else if !facts.tables.is_empty() {
        DatabaseCheck::NotEmpty(facts.tables.clone())
    } else if facts.can_create {
        DatabaseCheck::Empty
    } else {
        DatabaseCheck::CannotCreate
    }
}

/// Why `check` stops setup, or `None` when the database may be used.
fn refusal(check: &DatabaseCheck, place: &str) -> Option<String> {
    match check {
        DatabaseCheck::Empty | DatabaseCheck::ShareCraft => None,
        DatabaseCheck::NotEmpty(tables) => {
            let shown: Vec<&str> = tables.iter().take(10).map(String::as_str).collect();
            let more = tables.len().saturating_sub(shown.len());
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            Some(format!(
                "the database {place} holds tables that are not ShareCraft's ({}{more}); give \
                 an empty database or ShareCraft's own. Nothing was changed",
                shown.join(", ")
            ))
        }
        DatabaseCheck::CannotCreate => Some(format!(
            "the database account may not create tables in the public schema of {place}; grant \
             it CREATE on schema public, or use another account. Nothing was changed"
        )),
        DatabaseCheck::TooOld(version) => Some(format!(
            "the database server of {place} is PostgreSQL {}.{}; ShareCraft needs PostgreSQL {} \
             or later. Nothing was changed",
            version / 10_000,
            version % 10_000,
            MIN_POSTGRES_VERSION_NUM / 10_000
        )),
    }
}

/// Runs `setup` with `args`, reading passwords and missing answers from `input` (at a
/// `terminal`, asking for them; passwords without echo). Returns the closing summary, or with
/// `--check-only`, `ok`.
///
/// # Errors
/// A message for the person running it. It never holds a password or the database URL.
pub async fn run_setup(
    args: SetupArgs,
    input: &mut dyn BufRead,
    terminal: bool,
) -> Result<String, String> {
    let mut answers = Answers {
        input,
        terminal,
        secrets: Vec::new(),
    };
    let done = setup(&args, &mut answers).await;
    // Belt and braces: no message may carry a password read here, whatever wrote it.
    done.map_err(|message| answers.hide(message))
}

async fn setup(args: &SetupArgs, answers: &mut Answers<'_>) -> Result<String, String> {
    let path = args.settings.clone().unwrap_or_else(default_settings_path);
    let old = read_existing(&path)?;
    let old_values = match &old {
        Some(text) => settings_file::parse_values(&path, text).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let named = value_of(&old_values, DATABASE_URL)
        .map(str::trim)
        .filter(|url| !url.is_empty());
    let database = match named {
        // A check of answers that name no database: there is none to look at.
        None if args.check_only && !args.names_a_database() => None,
        Some(url) => Some({
            if args.names_a_database() {
                return Err(format!(
                    "{} already names a database: --database and the --db-… options are only \
                     for the first setup",
                    path.display()
                ));
            }
            let own = own_from_settings(&old_values, url);
            Database {
                url: DatabaseUrl::new(url),
                place: own
                    .as_ref()
                    .map_or_else(|| place_of(url), |own| own_place(&own.cluster)),
                first: false,
                own,
            }
        }),
        None => Some(first_database(args, answers)?),
    };
    match database {
        Some(database) if !args.check_only => {
            finish(args, &path, old.as_deref(), &old_values, &database, answers).await
        }
        database => {
            let database = database.as_ref();
            check_only(args, &path, old.as_deref(), &old_values, database, answers).await
        }
    }
}

/// The database setup uses, and how the summary names it.
struct Database {
    url: DatabaseUrl,
    /// `host:port/name`, or for ShareCraft's own, where it is.
    place: String,
    /// Whether this is the first setup, which writes `DATABASE_URL`.
    first: bool,
    /// ShareCraft's own PostgreSQL, if it is that.
    own: Option<Own>,
}

/// ShareCraft's own PostgreSQL, which setup makes (the first time) or starts while it works.
struct Own {
    cluster: OwnPostgres,
    /// On the first setup, the password of the role `sharecraft` to make; `None` when the
    /// cluster is made already.
    new_role_password: Option<String>,
}

/// How the summary names ShareCraft's own database.
fn own_place(cluster: &OwnPostgres) -> String {
    format!(
        "ShareCraft's own PostgreSQL in {} (127.0.0.1:{})",
        cluster.data.display(),
        cluster.port
    )
}

/// ShareCraft's own cluster as the settings file names it, if it does: its folders, and the
/// port of the database URL `url`.
fn own_from_settings(values: &[(String, String)], url: &str) -> Option<Own> {
    let data = value_of(values, PG_DATA)
        .map(str::trim)
        .filter(|data| !data.is_empty())?;
    let bin = value_of(values, PG_BIN).map(str::trim).unwrap_or_default();
    let port = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.port())
        .unwrap_or(DEFAULT_DB_PORT);
    Some(Own {
        cluster: OwnPostgres {
            bin: PathBuf::from(bin),
            data: PathBuf::from(data),
            port,
        },
        new_role_password: None,
    })
}

/// The first setup's database: ShareCraft's own, or an existing one.
fn first_database(args: &SetupArgs, answers: &mut Answers<'_>) -> Result<Database, String> {
    let choice = match args.database {
        Some(choice) => choice,
        None => parse_choice(&answers.text(
            None,
            "--database",
            "Database: own (ShareCraft's own PostgreSQL) or existing",
        )?)?,
    };
    match choice {
        DatabaseChoice::Own if args.names_existing() => Err(
            "the --db-… options are for --database existing; ShareCraft's own database takes \
             --pg-bin, --pg-data and --pg-port"
                .to_owned(),
        ),
        DatabaseChoice::Own => own_database(args, answers),
        DatabaseChoice::Existing if args.names_own() => {
            Err("--pg-bin, --pg-data and --pg-port are for --database own".to_owned())
        }
        DatabaseChoice::Existing => existing_database(args, answers),
    }
}

/// The first setup's own database: where it goes, its port and its role's new password.
fn own_database(args: &SetupArgs, answers: &mut Answers<'_>) -> Result<Database, String> {
    let bin = match &args.pg_bin {
        Some(bin) => bin.clone(),
        None => default_pg_bin()?,
    };
    let data = match &args.pg_data {
        Some(data) => data.clone(),
        None => default_pg_data()?,
    };
    let absolute = |path: &Path| {
        std::path::absolute(path)
            .map_err(|e| format!("cannot find the folder {}: {}", path.display(), e.kind()))
    };
    let port = match args.pg_port {
        Some(port) => port,
        None => own_postgres::free_port(own_postgres::FIRST_PORT)?,
    };
    let cluster = OwnPostgres {
        bin: absolute(&bin)?,
        data: absolute(&data)?,
        port,
    };
    let password = own_postgres::random_password()?;
    answers.secrets.push(password.clone());
    Ok(Database {
        url: database_url("127.0.0.1", port, OWN_NAME, OWN_NAME, &password, false),
        place: own_place(&cluster),
        first: true,
        own: Some(Own {
            cluster,
            new_role_password: Some(password),
        }),
    })
}

/// `<folder of exe>\pgsql\bin`: the installer puts `sharecraft-server.exe` and `pgsql\` in one
/// program folder (D562). Where that holds no `initdb` but the folder above has one in its own
/// `pgsql\bin`, the latter: the zip keeps the program in `bin\`.
#[cfg(any(windows, test))]
fn pg_bin_beside(exe: &Path) -> Option<PathBuf> {
    let program = exe.parent()?;
    let beside = program.join("pgsql").join("bin");
    let initdb = format!("initdb{}", std::env::consts::EXE_SUFFIX);
    if !beside.join(&initdb).is_file()
        && let Some(above) = program.parent().map(|up| up.join("pgsql").join("bin"))
        && above.join(&initdb).is_file()
    {
        return Some(above);
    }
    Some(beside)
}

/// [`pg_bin_beside`] this program.
fn default_pg_bin() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot find this program's folder: {}", e.kind()))?;
        pg_bin_beside(&exe).ok_or_else(|| format!("--pg-bin is required\n{SETUP_USAGE}"))
    }
    #[cfg(not(windows))]
    Err(format!("--pg-bin is required\n{SETUP_USAGE}"))
}

/// `C:\ProgramData\ShareCraft\db`, next to the system's settings file, whatever `--settings`
/// names (as the usage text says).
fn default_pg_data() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        default_settings_path()
            .parent()
            .map(|folder| folder.join("db"))
            .ok_or_else(|| format!("--pg-data is required\n{SETUP_USAGE}"))
    }
    #[cfg(not(windows))]
    Err(format!("--pg-data is required\n{SETUP_USAGE}"))
}

/// Where a first setup keeps the files when `--data` is not given: on Windows,
/// `C:\ProgramData\ShareCraft\data`, next to the system's settings file as the database folder is
/// ([`default_pg_data`]); elsewhere `None`, leaving the server's own default.
fn default_data() -> Option<PathBuf> {
    if cfg!(windows) {
        default_settings_path()
            .parent()
            .map(|folder| folder.join("data"))
    } else {
        None
    }
}

/// The first setup's existing database, from the options, the answers and the password.
fn existing_database(args: &SetupArgs, answers: &mut Answers<'_>) -> Result<Database, String> {
    let host = checked_host(answers.text(
        args.db_host.clone(),
        "--db-host",
        "Database server (host name or address)",
    )?)?;
    let port = args.db_port.unwrap_or(DEFAULT_DB_PORT);
    let name = answers.text(args.db_name.clone(), "--db-name", "Database name")?;
    let user = answers.text(args.db_user.clone(), "--db-user", "Database account")?;
    let password = answers.secret(
        &format!("Password of the database account {user}: "),
        "the database password is required: give it as the first line of standard input",
    )?;
    answers.secrets.push(encode(&password));
    Ok(Database {
        url: database_url(&host, port, &name, &user, &password, args.db_tls),
        place: format!("{host}:{port}/{name}"),
        first: true,
        own: None,
    })
}

/// `host:port/name` of the database URL `url`, without the account or password.
fn place_of(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) => format!(
            "{}:{}/{}",
            parsed.host_str().unwrap_or("localhost"),
            parsed.port().unwrap_or(DEFAULT_DB_PORT),
            decode(parsed.path().trim_start_matches('/'))
        ),
        Err(_) => "the database in the settings file".to_owned(),
    }
}

/// The settings file as setup would write it, and as the server would read it: if the server
/// would refuse it, nothing is written. `database` is `None` only for a check that names none.
fn new_settings(
    args: &SetupArgs,
    path: &Path,
    old_text: Option<&str>,
    old_values: &[(String, String)],
    database: Option<&Database>,
    scanner_port: Option<u16>,
    answers: &mut Answers<'_>,
) -> Result<(String, Config), String> {
    let first = database.is_none_or(|database| database.first);
    let mut changes = setting_changes(args, old_values, first, answers)?;
    if let Some(port) = scanner_port {
        set(&mut changes, SCANNER_PORT, Some(port.to_string()));
    }
    if let Some(database) = database
        && database.first
    {
        if let Some(own) = &database.own {
            changes.insert(0, (PG_DATA, Some(path_text(&own.cluster.data)?)));
            changes.insert(0, (PG_BIN, Some(path_text(&own.cluster.bin)?)));
        }
        changes.insert(0, (DATABASE_URL, Some(database.url.expose().to_owned())));
    }
    let changes: Vec<(&str, Option<&str>)> = changes
        .iter()
        .map(|(name, value)| (*name, value.as_deref()))
        .collect();
    let text = settings_file::updated_text(old_text.unwrap_or_default(), &changes)
        .map_err(|e| e.to_string())?;
    // The file as the server would read it: if the server would refuse it, nothing is written.
    let values = settings_file::parse_values(path, &text).map_err(|e| e.to_string())?;
    let config = Config::from_lookup(&|name| {
        value_of(&values, name).map(str::to_owned).or_else(|| {
            // With no database named, any will do to judge the other settings.
            (database.is_none() && name == DATABASE_URL)
                .then(|| "postgres://localhost/sharecraft".to_owned())
        })
    })
    .map_err(|e| format!("the server would refuse these settings, so nothing was changed: {e}"))?;
    Ok((text, config))
}

/// The port `--scanner-port` asks for.
fn scanner_port(args: &SetupArgs) -> Result<Option<u16>, String> {
    Ok(match args.scanner_port {
        None => None,
        Some(ScannerPort::Port(port)) => Some(port),
        Some(ScannerPort::Auto) => Some(first_free_scanner_port().ok_or_else(|| {
            format!(
                "no free port for the stand-in scanner between {} and {}",
                SCANNER_PORTS.start(),
                SCANNER_PORTS.end()
            )
        })?),
    })
}

/// Connects to `database` and refuses it if ShareCraft may not use it.
async fn usable(database: &Database) -> Result<(Db, DatabaseCheck), String> {
    let db = Db::connect(database.url.expose()).await.map_err(|e| {
        format!(
            "cannot connect to the database {}: {e}. Nothing was changed",
            database.place
        )
    })?;
    let found = check(&db).await?;
    match refusal(&found, &database.place) {
        Some(refused) => Err(refused),
        None => Ok((db, found)),
    }
}

/// `--check-only`: what [`finish`] checks, changing nothing.
async fn check_only(
    args: &SetupArgs,
    path: &Path,
    old_text: Option<&str>,
    old_values: &[(String, String)],
    database: Option<&Database>,
    answers: &mut Answers<'_>,
) -> Result<String, String> {
    let port = scanner_port(args)?;
    new_settings(args, path, old_text, old_values, database, port, answers)?;
    // A folder not made yet is the installer's to make and narrow before the real setup.
    if path.parent().is_some_and(Path::is_dir) {
        check_folder(path)?;
    }
    let connect = match database {
        Some(database) => match &database.own {
            Some(own) => check_own(own)?,
            None => true,
        },
        None => false,
    };
    let mut users = Vec::new();
    if let Some(database) = database.filter(|_| connect) {
        let (db, found) = usable(database).await?;
        // An empty database has no accounts to read.
        if found == DatabaseCheck::ShareCraft {
            users = db
                .users()
                .await
                .map_err(|e| format!("cannot read the accounts: {e}"))?;
        }
    }
    let has_admin = users.iter().any(|user| user.is_admin && !user.disabled);
    if !args.no_admin && !has_admin && args.admin_email.is_some() {
        let admin = admin_answers(args, answers)?;
        let cannot = |e: AccountError| format!("cannot create the administrator: {e}");
        records::check_new_user(&NewUser {
            email: &admin.email,
            name: &admin.name,
            password: &admin.password,
            is_admin: true,
        })
        .map_err(cannot)?;
        if users
            .iter()
            .any(|user| user.email.eq_ignore_ascii_case(admin.email.trim()))
        {
            return Err(cannot(AccountError::EmailTaken));
        }
    }
    Ok("ok".to_owned())
}

/// Checks ShareCraft's own cluster without making or starting it; whether it runs, so that its
/// database can be looked at.
fn check_own(own: &Own) -> Result<bool, String> {
    let cluster = &own.cluster;
    if own.new_role_password.is_some() {
        cluster.check_programs()?;
        // As with the settings folder: one not made yet is the installer's to narrow.
        let folder_there = cluster.data.parent().is_some_and(Path::is_dir);
        check_new_cluster(cluster, folder_there)?;
        Ok(false)
    } else {
        check_made_cluster(cluster)?;
        cluster.check_programs()?;
        cluster.is_running()
    }
}

/// The rest of setup, once the database is known (shared with setup with ShareCraft's own
/// PostgreSQL): checks the settings and the database, migrates it, creates the first
/// administrator, sets the scanner and only then writes the settings file.
async fn finish(
    args: &SetupArgs,
    path: &Path,
    old_text: Option<&str>,
    old_values: &[(String, String)],
    database: &Database,
    answers: &mut Answers<'_>,
) -> Result<String, String> {
    let port = scanner_port(args)?;
    let (text, config) = new_settings(
        args,
        path,
        old_text,
        old_values,
        Some(database),
        port,
        answers,
    )?;
    check_folder(path)?;

    // Declared before the connection, so that it is dropped after it: the cluster stops (and a
    // cluster made by a failed first setup goes) once the connection has closed.
    let mut own_run = match &database.own {
        Some(own) => Some(ready_own(own).await?),
        None => None,
    };
    let (db, _) = usable(database).await?;
    db.migrate()
        .await
        .map_err(|e| format!("cannot migrate the database: {e}"))?;
    let has_admin = db
        .users()
        .await
        .map_err(|e| format!("cannot read the accounts: {e}"))?
        .iter()
        .any(|user| user.is_admin && !user.disabled);
    if !args.no_admin && !has_admin && (database.first || args.admin_email.is_some()) {
        let admin = admin_answers(args, answers)?;
        db.create_user(
            None,
            NewUser {
                email: &admin.email,
                name: &admin.name,
                password: &admin.password,
                is_admin: true,
            },
        )
        .await
        .map_err(|e| format!("cannot create the administrator: {e}"))?;
    }
    if let Some(port) = port {
        db.set_scanner_url_as_server(&scanner_url(port))
            .await
            .map_err(|e| format!("cannot set the scanner: {e}"))?;
    }

    // Checked again just before writing: the folder may have changed during the database work.
    check_folder(path)?;
    settings_file::write(path, &text).map_err(|e| e.to_string())?;
    if let Err(e) = settings_file::check_private(path) {
        match old_text {
            // Passwords must not stay where others can read them: a file made here goes again.
            None => {
                let _ = std::fs::remove_file(path);
            }
            // On a rerun the file as it was comes back, written the same way.
            Some(old) => {
                if let Err(restore) = settings_file::write(path, old) {
                    return Err(format!(
                        "{e}; and the previous settings could not be put back: {restore}"
                    ));
                }
            }
        }
        return Err(e.to_string());
    }
    if let Some(run) = &mut own_run {
        run.made = None;
    }
    Ok(summary(&config, path, &database.place))
}

/// ShareCraft's own cluster while setup works with it: stopped when dropped if setup started
/// it, and, if this setup made it and has not finished, deleted.
struct OwnRun {
    running: Option<Running>,
    /// The cluster's folder, while it is one this setup made and may still take away, and
    /// whether that folder was there (empty) before.
    made: Option<(PathBuf, bool)>,
}

impl Drop for OwnRun {
    fn drop(&mut self) {
        // Stopped first: a running server holds its files.
        drop(self.running.take());
        if let Some((data, existed)) = self.made.take()
            && let Err(e) = remove_cluster(&data, existed)
        {
            // A drop cannot return an error: whoever ran setup learns of what is left this way.
            eprintln!(
                "sharecraft-server: the database setup began in {} could not be removed ({}); \
                 delete that folder before running setup again",
                data.display(),
                e.kind()
            );
        }
    }
}

/// Removes the cluster setup made in `data`: the folder, or if it was there before, what it
/// holds.
fn remove_cluster(data: &Path, existed: bool) -> std::io::Result<()> {
    if !existed {
        return std::fs::remove_dir_all(data);
    }
    for entry in std::fs::read_dir(data)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Refuses a cluster made earlier whose programs the settings file does not name, or that is
/// not there.
fn check_made_cluster(cluster: &OwnPostgres) -> Result<(), String> {
    if cluster.bin.as_os_str().is_empty() {
        return Err(format!(
            "the settings file names ShareCraft's own database in {} but not its PostgreSQL \
             programs: set {PG_BIN} in the settings file to PostgreSQL's bin folder",
            cluster.data.display()
        ));
    }
    if !cluster.is_made() {
        return Err(format!(
            "the settings file names ShareCraft's own database in {}, but there is none there",
            cluster.data.display()
        ));
    }
    Ok(())
}

/// Refuses a folder a new cluster may not be made in: one others can read (when
/// `judge_readers`), one that holds a database or anything else. Whether it is there already.
fn check_new_cluster(cluster: &OwnPostgres, judge_readers: bool) -> Result<bool, String> {
    if judge_readers {
        // The installer gives PostgreSQL's service full control of the cluster's folder.
        own_postgres::check_private_folder(&cluster.data, &[own_postgres::POSTGRES_SERVICE])?;
    }
    if cluster.is_made() {
        return Err(format!(
            "{} holds a database already, which no settings file names; give another --pg-data, \
             or move that folder away. Nothing was changed",
            cluster.data.display()
        ));
    }
    let existed = cluster.data.exists();
    let empty = !existed
        || std::fs::read_dir(&cluster.data)
            .map_err(|e| format!("cannot read {}: {}", cluster.data.display(), e.kind()))?
            .next()
            .is_none();
    if !empty {
        return Err(format!(
            "{} is not empty: ShareCraft's own database needs an empty or new folder. Nothing \
             was changed",
            cluster.data.display()
        ));
    }
    Ok(existed)
}

/// Readies ShareCraft's own cluster: on the first setup makes it (initdb with a superuser
/// password used only here), starts it and makes the role and the database `sharecraft`; on a
/// later one starts it unless it runs already (its service may run it).
async fn ready_own(own: &Own) -> Result<OwnRun, String> {
    let cluster = &own.cluster;
    let Some(role_password) = &own.new_role_password else {
        check_made_cluster(cluster)?;
        let running = if cluster.is_running()? {
            None
        } else {
            Some(cluster.start()?)
        };
        return Ok(OwnRun {
            running,
            made: None,
        });
    };
    let existed = check_new_cluster(cluster, true)?;
    // The superuser's password is used for the next few steps and kept nowhere.
    let superuser_password = own_postgres::random_password()?;
    let mut run = OwnRun {
        running: None,
        made: None,
    };
    if let Err(e) = cluster.init(&superuser_password) {
        // initdb leaves no cluster when it fails; a folder made for it goes too.
        if !existed {
            let _ = std::fs::remove_dir(&cluster.data);
        }
        return Err(format!("{e}. Nothing was changed"));
    }
    run.made = Some((cluster.data.clone(), existed));
    run.running = Some(cluster.start()?);
    records::Db::create_owned_database(
        cluster.port,
        own_postgres::SUPERUSER,
        &superuser_password,
        OWN_NAME,
        role_password,
    )
    .await
    .map_err(|e| format!("cannot make ShareCraft's database and its account: {e}"))?;
    Ok(run)
}

/// `path` as the settings file holds it.
fn path_text(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        format!(
            "{} is not a name the settings file can hold",
            path.display()
        )
    })
}

/// The settings `args` change, in order; `None` removes one.
fn setting_changes(
    args: &SetupArgs,
    old_values: &[(String, String)],
    first: bool,
    answers: &mut Answers<'_>,
) -> Result<Vec<(&'static str, Option<String>)>, String> {
    let mut changes = Vec::new();
    let public = match &args.public_address {
        Some(public) => Some(public.clone()),
        None if first && !args.check_only => Some(parse_public(&answers.text(
            None,
            "--public-address",
            "Public address (https://…, or local for this computer only)",
        )?)?),
        None => None,
    };
    match public {
        Some(PublicAddress::Local) => {
            for name in [
                PUBLIC_URL,
                PROXIES,
                TLS,
                ACME_EMAIL,
                ACME_DIRECTORY,
                TLS_CERT,
                TLS_KEY,
                REDIRECT_ADDR,
            ] {
                set(&mut changes, name, None);
            }
            // Local means loopback: an address for other machines goes too.
            let remote = value_of(old_values, ADDR).is_some_and(|addr| {
                !addr
                    .trim()
                    .parse::<SocketAddr>()
                    .is_ok_and(|addr| addr.ip().is_loopback())
            });
            if remote && args.listen.is_none() {
                set(&mut changes, ADDR, None);
            }
        }
        Some(PublicAddress::Url(url)) => set(&mut changes, PUBLIC_URL, Some(url)),
        None => {}
    }
    if let Some(mode) = args.https {
        let value = match mode {
            HttpsMode::Off => None,
            HttpsMode::Acme => Some("acme".to_owned()),
            HttpsMode::Files => Some("files".to_owned()),
        };
        set(&mut changes, TLS, value);
    }
    for (name, value) in [
        (ACME_EMAIL, &args.acme_email),
        (TLS_CERT, &args.tls_cert),
        (TLS_KEY, &args.tls_key),
    ] {
        if let Some(value) = value {
            set(&mut changes, name, Some(value.trim().to_owned()));
        }
    }
    if let Some(list) = &args.proxies {
        let list = list.trim();
        if list.is_empty() || list == "none" {
            set(&mut changes, PROXIES, None);
        } else {
            set(&mut changes, PROXIES, Some(list.to_owned()));
            if args.listen.is_none() && any_remote(list) {
                set(&mut changes, ADDR, Some(PROXIED_ADDR.to_owned()));
            }
        }
    }
    // HTTPS listens on 443 unless told otherwise: an address written earlier (behind a proxy,
    // say) goes.
    if matches!(args.https, Some(HttpsMode::Acme | HttpsMode::Files)) && args.listen.is_none() {
        set(&mut changes, ADDR, None);
    }
    if let Some(listen) = &args.listen {
        set(&mut changes, ADDR, Some(listen.trim().to_owned()));
    }
    if let Some(editors) = &args.live_editors {
        let editors = editors.trim();
        set(
            &mut changes,
            LIVE_EDITORS,
            (!editors.is_empty()).then(|| editors.to_owned()),
        );
    }
    if let Some(data) = &args.data {
        set(&mut changes, DATA, Some(data.trim().to_owned()));
    } else if first
        && value_of(old_values, DATA).is_none_or(|data| data.trim().is_empty())
        && let Some(data) = default_data()
    {
        set(&mut changes, DATA, Some(path_text(&data)?));
    }
    Ok(changes)
}

/// Puts `name` = `value` last in `changes`, replacing an earlier change of it.
fn set(
    changes: &mut Vec<(&'static str, Option<String>)>,
    name: &'static str,
    value: Option<String>,
) {
    changes.retain(|(other, _)| *other != name);
    changes.push((name, value));
}

/// Whether the trusted-proxy `list` names an address that is not loopback.
fn any_remote(list: &str) -> bool {
    list.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            let address = entry.split_once('/').map_or(entry, |(address, _)| address);
            !address.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        })
}

/// The first administrator.
struct Admin {
    email: String,
    name: String,
    password: String,
}

fn admin_answers(args: &SetupArgs, answers: &mut Answers<'_>) -> Result<Admin, String> {
    let email = answers.text(
        args.admin_email.clone(),
        "--admin-email",
        "First administrator's email",
    )?;
    let name = match &args.admin_name {
        Some(name) => name.clone(),
        None if answers.terminal => answers
            .text(None, "--admin-name", "First administrator's name")
            .unwrap_or_else(|_| DEFAULT_ADMIN_NAME.to_owned()),
        None => DEFAULT_ADMIN_NAME.to_owned(),
    };
    let missing = "the administrator's password is required: give it on the line of standard \
                   input after the database password, if any";
    let password = answers.secret("First administrator's password: ", missing)?;
    if answers.terminal {
        let again = answers.secret("The same password again: ", missing)?;
        if again != password {
            return Err("the two passwords differ; nothing was changed".to_owned());
        }
    }
    Ok(Admin {
        email,
        name,
        password,
    })
}

/// The settings file `path`'s text, after checking only the service and administrators can
/// read it; `None` when there is none yet.
fn read_existing(path: &Path) -> Result<Option<String>, String> {
    match settings_file::check_private(path) {
        Ok(()) => {}
        Err(SettingsFileError::Missing(_)) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    std::fs::read_to_string(path)
        .map(Some)
        .map_err(|e| format!("cannot read settings file {}: {}", path.display(), e.kind()))
}

/// On Windows, refuses a settings folder others can read: setup sets no permissions itself
/// (ruling P5); the installer narrows the folder and the file inherits them. A folder not made
/// yet would inherit from the nearest folder above it that exists, so that one is checked.
fn check_folder(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    if let Some(folder) = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .and_then(|folder| folder.ancestors().find(|above| above.is_dir()))
    {
        match settings_file::other_reader(folder) {
            Ok(None) => {}
            Ok(Some(who)) => {
                return Err(format!(
                    "the folder {} can be read by {who}: the settings file holds passwords, so \
                     only the service account and administrators may read it. Nothing was \
                     written",
                    folder.display()
                ));
            }
            Err(e) => {
                return Err(format!(
                    "cannot read who may open {}: {}",
                    folder.display(),
                    e.kind()
                ));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

/// The closing summary.
fn summary(config: &Config, path: &Path, place: &str) -> String {
    let open = config.deployment.production().map_or_else(
        || format!("http://{}", config.addr),
        |production| production.public.origin().to_owned(),
    );
    format!(
        "ShareCraft is set up.\n\
         Open: {open}\n\
         Settings: {}   (change one with: sharecraft-server setup --<option> …)\n\
         Database: {place}\n\
         Files: {}",
        path.display(),
        config.data_dir.display()
    )
}

/// Where answers come from, and the passwords read so far (kept out of every message).
struct Answers<'a> {
    input: &'a mut dyn BufRead,
    terminal: bool,
    secrets: Vec<String>,
}

impl Answers<'_> {
    /// `given`, or else at a terminal the answer to `question`.
    fn text(
        &mut self,
        given: Option<String>,
        option: &str,
        question: &str,
    ) -> Result<String, String> {
        if let Some(given) = given {
            return Ok(given);
        }
        let required = || format!("{option} is required\n{SETUP_USAGE}");
        if !self.terminal {
            return Err(required());
        }
        eprint!("{question}: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        self.input
            .read_line(&mut line)
            .map_err(|e| format!("cannot read the answer: {}", e.kind()))?;
        let answer = line.trim();
        if answer.is_empty() {
            return Err(required());
        }
        Ok(answer.to_owned())
    }

    /// A password: at a terminal typed without echo, else the next line of input.
    fn secret(&mut self, prompt: &str, missing: &str) -> Result<String, String> {
        let read = read_secret(self.input, self.terminal, prompt)
            .map_err(|e| format!("cannot read the password: {}", e.kind()))?;
        let secret = read.ok_or_else(|| missing.to_owned())?;
        self.secrets.push(secret.clone());
        Ok(secret)
    }

    /// `message` with every password read here (of four characters or more) hidden.
    fn hide(&self, mut message: String) -> String {
        for secret in &self.secrets {
            if secret.chars().count() >= 4 && message.contains(secret.as_str()) {
                message = message.replace(secret.as_str(), "[hidden]");
            }
        }
        message
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use std::str::FromStr;

    use sqlx::ConnectOptions;
    use sqlx::postgres::{PgConnectOptions, PgSslMode};

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn database_url_encodes_every_awkward_character() {
        let password = "p@ss:w/rd %#x y";
        let url = database_url("db.example.com", 5432, "share", "app@corp", password, true);
        let parsed = PgConnectOptions::from_str(url.expose()).unwrap();
        assert_eq!(parsed.get_host(), "db.example.com");
        assert_eq!(parsed.get_port(), 5432);
        assert_eq!(parsed.get_database(), Some("share"));
        assert_eq!(parsed.get_username(), "app@corp");
        assert!(matches!(parsed.get_ssl_mode(), PgSslMode::Require));
        // sqlx has no getter for the password: compare it as sqlx itself writes it back.
        let expected = PgConnectOptions::new().password(password).to_url_lossy();
        assert_eq!(parsed.to_url_lossy().password(), expected.password());
        assert!(expected.password().is_some());
        // Without TLS no sslmode is named, and a name with a space survives too.
        let url = database_url("::1", 5433, "my db", "ann", "pw", false);
        let parsed = PgConnectOptions::from_str(url.expose()).unwrap();
        assert_eq!(parsed.get_port(), 5433);
        assert_eq!(parsed.get_database(), Some("my db"));
        assert!(!url.expose().contains("sslmode"));
    }

    #[test]
    fn parse_setup_reads_every_option() {
        let parsed = parse_setup(&args(&[
            "--database",
            "existing",
            "--db-host",
            "db.example.com",
            "--db-port",
            "6432",
            "--db-name",
            "share",
            "--db-user",
            "app",
            "--db-tls",
            "--public-address",
            "https://share.example.com",
            "--https",
            "acme",
            "--acme-email",
            "it@example.com",
            "--proxies",
            "10.0.0.4",
            "--listen",
            "0.0.0.0:8787",
            "--live-editors",
            "gridcraft",
            "--data",
            "D:/ShareCraft",
            "--admin-email",
            "a@example.com",
            "--admin-name",
            "Ann",
            "--settings",
            "s.env",
        ]))
        .unwrap();
        assert_eq!(parsed.database, Some(DatabaseChoice::Existing));
        assert_eq!(parsed.db_port, Some(6432));
        assert!(parsed.db_tls);
        assert_eq!(
            parsed.public_address,
            Some(PublicAddress::Url("https://share.example.com".into()))
        );
        assert_eq!(parsed.https, Some(HttpsMode::Acme));
        assert_eq!(parsed.settings, Some(PathBuf::from("s.env")));
        assert_eq!(parsed.admin_name.as_deref(), Some("Ann"));
        assert_eq!(
            parse_setup(&args(&["--public-address", "local", "--no-admin"])).unwrap(),
            SetupArgs {
                public_address: Some(PublicAddress::Local),
                no_admin: true,
                ..SetupArgs::default()
            }
        );
    }

    #[test]
    fn parse_setup_refuses_unknown_and_password_options() {
        let error = parse_setup(&args(&["--colour", "blue"])).unwrap_err();
        assert!(error.contains("--colour"), "{error}");
        for option in ["--db-password", "--admin-password", "--password"] {
            let error = parse_setup(&args(&[option, "hunter2"])).unwrap_err();
            assert!(error.contains("standard input"), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
        for bad in [
            &["--database", "maybe"][..],
            &["--https", "on"],
            &["--db-port", "0"],
            &["--db-port", "x"],
            &["--db-host"],
            &["--db-host", "a", "--db-host", "b"],
            &["--db-host", "db/x"],
            &["--public-address", "http://share.example.com"],
            &["--no-admin", "--admin-email", "a@example.com"],
        ] {
            assert!(parse_setup(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn non_terminal_missing_answer() {
        let folder = tempfile::tempdir().unwrap();
        let wanted = SetupArgs {
            settings: Some(folder.path().join("sharecraft.env")),
            database: Some(DatabaseChoice::Existing),
            db_name: Some("share".into()),
            db_user: Some("app".into()),
            public_address: Some(PublicAddress::Local),
            ..SetupArgs::default()
        };
        let error = run_setup(wanted, &mut &b"pw\n"[..], false)
            .await
            .unwrap_err();
        assert!(error.contains("--db-host is required"), "{error}");
        assert!(!folder.path().join("sharecraft.env").exists());
        // Without --database either, that is asked for first.
        let wanted = SetupArgs {
            settings: Some(folder.path().join("sharecraft.env")),
            ..SetupArgs::default()
        };
        let error = run_setup(wanted, &mut &b""[..], false).await.unwrap_err();
        assert!(error.contains("--database is required"), "{error}");
    }

    fn facts(version_num: i32, tables: &[&str], can_create: bool) -> DatabaseFacts {
        DatabaseFacts {
            version_num,
            tables: tables.iter().map(|t| (*t).to_owned()).collect(),
            can_create,
        }
    }

    #[test]
    fn judge_versions_and_privileges() {
        assert_eq!(
            judge(&facts(140_005, &[], true)),
            DatabaseCheck::TooOld(140_005)
        );
        assert_eq!(
            refusal(&DatabaseCheck::TooOld(140_005), "db:5432/share").as_deref(),
            Some(
                "the database server of db:5432/share is PostgreSQL 14.5; ShareCraft needs \
                 PostgreSQL 15 or later. Nothing was changed"
            )
        );
        assert_eq!(
            judge(&facts(149_999, &[], true)),
            DatabaseCheck::TooOld(149_999)
        );
        assert_eq!(judge(&facts(150_000, &[], true)), DatabaseCheck::Empty);
        assert_eq!(
            judge(&facts(180_001, &["_sqlx_migrations", "users"], true)),
            DatabaseCheck::ShareCraft
        );
        assert_eq!(
            judge(&facts(180_001, &[], false)),
            DatabaseCheck::CannotCreate
        );
        assert_eq!(
            judge(&facts(180_001, &["_sqlx_migrations"], false)),
            DatabaseCheck::CannotCreate
        );
        assert_eq!(
            judge(&facts(180_001, &["invoices"], false)),
            DatabaseCheck::NotEmpty(vec!["invoices".to_owned()])
        );
        assert!(
            refusal(&DatabaseCheck::CannotCreate, "p")
                .unwrap()
                .contains("CREATE")
        );
        assert_eq!(refusal(&DatabaseCheck::Empty, "p"), None);
        assert_eq!(refusal(&DatabaseCheck::ShareCraft, "p"), None);
    }

    #[tokio::test]
    async fn own_and_existing_options_do_not_mix() {
        let parsed = parse_setup(&args(&[
            "--database",
            "own",
            "--pg-bin",
            "pg/bin",
            "--pg-data",
            "pg/data",
            "--pg-port",
            "55500",
        ]))
        .unwrap();
        assert_eq!(parsed.database, Some(DatabaseChoice::Own));
        assert_eq!(parsed.pg_bin, Some(PathBuf::from("pg/bin")));
        assert_eq!(parsed.pg_data, Some(PathBuf::from("pg/data")));
        assert_eq!(parsed.pg_port, Some(55500));
        let error = parse_setup(&args(&["--pg-port", "0"])).unwrap_err();
        assert!(error.contains("--pg-port"), "{error}");

        let folder = tempfile::tempdir().unwrap();
        let settings = Some(folder.path().join("sharecraft.env"));
        let mixed = SetupArgs {
            settings: settings.clone(),
            database: Some(DatabaseChoice::Own),
            db_host: Some("db.example.com".into()),
            ..SetupArgs::default()
        };
        let error = run_setup(mixed, &mut &b""[..], false).await.unwrap_err();
        assert!(error.contains("--database existing"), "{error}");
        let mixed = SetupArgs {
            settings,
            database: Some(DatabaseChoice::Existing),
            pg_data: Some(folder.path().join("db")),
            ..SetupArgs::default()
        };
        let error = run_setup(mixed, &mut &b""[..], false).await.unwrap_err();
        assert!(error.contains("--database own"), "{error}");
        assert!(!folder.path().join("db").exists());
    }

    #[tokio::test]
    async fn rerun_without_pg_bin_names_the_setting() {
        let values = vec![(PG_DATA.to_owned(), "J:/nowhere/db".to_owned())];
        let own =
            own_from_settings(&values, "postgres://sharecraft@127.0.0.1:55432/sharecraft").unwrap();
        let Err(error) = ready_own(&own).await else {
            panic!("a cluster without its programs was readied");
        };
        assert!(error.contains(PG_BIN), "{error}");
        assert!(!error.contains("--pg-bin"), "{error}");
    }

    #[test]
    fn a_stray_argument_is_shown_only_when_it_cannot_hold_a_secret() {
        for bad in ["postgres://u:s3cret@db/x", "s3cret@db", "pw=s3cret"] {
            let error = parse_setup(&args(&[bad])).unwrap_err();
            assert!(!error.contains("s3cret"), "{error}");
        }
        let error = parse_setup(&args(&["abcdefghijklmnopqrstuvwxyz"])).unwrap_err();
        assert!(error.contains("\"abcdefghijklmnopqrst\""), "{error}");
        assert!(!error.contains("uvwxyz"), "{error}");
    }

    #[test]
    fn parse_setup_reads_check_only_and_the_scanner_port() {
        let parsed = parse_setup(&args(&["--check-only", "--scanner-port", "auto"])).unwrap();
        assert!(parsed.check_only);
        assert_eq!(parsed.scanner_port, Some(ScannerPort::Auto));
        let parsed = parse_setup(&args(&["--scanner-port", "1350"])).unwrap();
        assert!(!parsed.check_only);
        assert_eq!(parsed.scanner_port, Some(ScannerPort::Port(1350)));
        for bad in ["x", "0", "70000"] {
            let error = parse_setup(&args(&["--scanner-port", bad])).unwrap_err();
            assert!(error.contains("--scanner-port"), "{error}");
        }
        assert!(SETUP_USAGE.contains("--check-only"));
        assert!(SETUP_USAGE.contains("--scanner-port auto|<port>"));
    }

    #[test]
    fn pg_bin_fallback() {
        let folder = tempfile::tempdir().unwrap();
        let exe = folder.path().join("bin").join("sharecraft-server.exe");
        let above = folder.path().join("pgsql").join("bin");
        std::fs::create_dir_all(&above).unwrap();
        std::fs::write(
            above.join(format!("initdb{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .unwrap();
        assert_eq!(pg_bin_beside(&exe), Some(above));
        // PostgreSQL beside the program wins.
        let beside = folder.path().join("bin").join("pgsql").join("bin");
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(
            beside.join(format!("initdb{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .unwrap();
        assert_eq!(pg_bin_beside(&exe), Some(beside));
    }

    #[test]
    fn postgresql_is_looked_for_in_the_program_folder() {
        let program = Path::new("ShareCraft");
        assert_eq!(
            pg_bin_beside(&program.join("sharecraft-server.exe")),
            Some(program.join("pgsql").join("bin"))
        );
    }

    /// The changes of `wanted` over `old`, on a first setup or a rerun.
    fn changes(
        wanted: &SetupArgs,
        old: &[(&str, &str)],
        first: bool,
    ) -> Vec<(&'static str, Option<String>)> {
        let old: Vec<(String, String)> = old
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let mut input: &[u8] = b"";
        let mut answers = Answers {
            input: &mut input,
            terminal: false,
            secrets: Vec::new(),
        };
        setting_changes(wanted, &old, first, &mut answers).unwrap()
    }

    /// What `changes` does to `name`: `None` when it is left alone.
    fn change<'a>(
        changes: &'a [(&'static str, Option<String>)],
        name: &str,
    ) -> Option<Option<&'a str>> {
        changes
            .iter()
            .find(|(other, _)| *other == name)
            .map(|(_, value)| value.as_deref())
    }

    #[test]
    fn a_first_setup_on_windows_names_the_data_folder() {
        let first = SetupArgs {
            public_address: Some(PublicAddress::Local),
            ..SetupArgs::default()
        };
        let folder = default_settings_path()
            .parent()
            .unwrap()
            .join("data")
            .display()
            .to_string();
        let expected = cfg!(windows).then_some(Some(folder.as_str()));
        assert_eq!(change(&changes(&first, &[], true), DATA), expected);
        // The system's folder, whatever --settings names.
        let elsewhere = SetupArgs {
            settings: Some(PathBuf::from("elsewhere").join("s.env")),
            ..first.clone()
        };
        assert_eq!(change(&changes(&elsewhere, &[], true), DATA), expected);
        // --data wins; a line already there, and a rerun, are left alone.
        let named = SetupArgs {
            data: Some("D:/files".into()),
            ..first.clone()
        };
        assert_eq!(
            change(&changes(&named, &[], true), DATA),
            Some(Some("D:/files"))
        );
        assert_eq!(
            change(&changes(&first, &[(DATA, "D:/kept")], true), DATA),
            None
        );
        assert_eq!(change(&changes(&first, &[], false), DATA), None);
    }

    #[test]
    fn turning_https_on_drops_an_earlier_listening_address() {
        let old = [(ADDR, PROXIED_ADDR)];
        for mode in [HttpsMode::Acme, HttpsMode::Files] {
            let wanted = SetupArgs {
                https: Some(mode),
                ..SetupArgs::default()
            };
            assert_eq!(change(&changes(&wanted, &old, false), ADDR), Some(None));
            let wanted = SetupArgs {
                listen: Some("0.0.0.0:8443".into()),
                ..wanted
            };
            assert_eq!(
                change(&changes(&wanted, &old, false), ADDR),
                Some(Some("0.0.0.0:8443"))
            );
        }
        for https in [None, Some(HttpsMode::Off)] {
            let wanted = SetupArgs {
                https,
                ..SetupArgs::default()
            };
            assert_eq!(change(&changes(&wanted, &old, false), ADDR), None);
        }
    }

    #[test]
    fn a_mistyped_password_option_never_shows_its_value() {
        for bad in [
            "--db-pw=s3cret-value",
            "--db-pass=s3cret-value",
            "--x=s3cret-value",
        ] {
            let error = parse_setup(&args(&[bad])).unwrap_err();
            assert!(!error.contains("s3cret-value"), "{error}");
            assert!(error.contains("standard input"), "{error}");
        }
        let error = parse_setup(&args(&["--x=s3cret-value", "--x=s3cret-value"])).unwrap_err();
        assert!(!error.contains("s3cret-value"), "{error}");
    }
}
