//! ShareCraft's own PostgreSQL (`setup --database own`, ruling P6): a private cluster made with
//! the programs of a PostgreSQL bin folder (the Windows installer's `pgsql\bin`; any PostgreSQL's
//! bin in tests), listening on 127.0.0.1 only, on its own port, every account signing in with
//! a SCRAM password.
//!
//! The rules are those `packaging/windows/scripts/common.ps1` proved: the superuser password
//! reaches `initdb` only through `--pwfile`, in a file only this user can read that is deleted
//! straight after, also when `initdb` fails; the PostgreSQL programs get no `PG*` variable of
//! this process; and on Windows, where they read their arguments in the Windows code page, every
//! path they are given is plain ASCII (a folder's short 8.3 name when it has other letters).
//!
//! The one Windows call for those short names is the only unsafe code here.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The cluster's superuser, made by `initdb`.
pub const SUPERUSER: &str = "postgres";
/// The port `setup` starts looking for a free one from, when `--pg-port` is not given.
pub const FIRST_PORT: u16 = 55432;
/// How long `pg_ctl` waits for the server to start or stop, in seconds.
const WAIT_SECONDS: &str = "60";
/// The letters of [`random_password`].
const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// A private PostgreSQL cluster: the programs in `bin`, the cluster in `data`, listening on
/// 127.0.0.1:`port`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnPostgres {
    pub bin: PathBuf,
    pub data: PathBuf,
    pub port: u16,
}

/// The cluster, started by [`OwnPostgres::start`]; it is stopped (`pg_ctl stop -m fast`) when
/// this is dropped, unless [`Running::keep`] says otherwise.
#[derive(Debug)]
pub struct Running {
    cluster: Option<OwnPostgres>,
}

impl Running {
    /// Stops the cluster now.
    ///
    /// # Errors
    /// When `pg_ctl stop` fails.
    pub fn stop(mut self) -> Result<(), String> {
        match self.cluster.take() {
            Some(cluster) => cluster.stop().map(|_| ()),
            None => Ok(()),
        }
    }

    /// Leaves the cluster running after this is dropped.
    pub fn keep(mut self) {
        self.cluster = None;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(cluster) = self.cluster.take()
            && let Err(e) = cluster.stop()
        {
            // A drop cannot return an error: whoever ran this learns of the running server here.
            // Not every error names the cluster (`cannot run pg_ctl`), so this line does.
            eprintln!(
                "sharecraft-server: {e}; the PostgreSQL cluster in {} may still be running",
                cluster.data.display()
            );
        }
    }
}

impl OwnPostgres {
    /// Whether `data` holds a cluster already (`PG_VERSION`).
    #[must_use]
    pub fn is_made(&self) -> bool {
        self.data.join("PG_VERSION").is_file()
    }

    /// Makes the cluster with `initdb` unless `data` holds one already, then has it listen on
    /// 127.0.0.1:`port` only. The superuser is [`SUPERUSER`] with `superuser_password`, which
    /// reaches `initdb` through `--pwfile` in a file next to `data` that only this user can read
    /// and that is deleted before this returns. `initdb` refuses a `data` that holds anything.
    ///
    /// # Errors
    /// When the folder next to `data` can be read by others (Windows), a path cannot be given to
    /// the PostgreSQL programs, or `initdb` fails (its last lines of output are given; they hold
    /// no password).
    pub fn init(&self, superuser_password: &str) -> Result<(), String> {
        if self.is_made() {
            return Ok(());
        }
        if superuser_password.is_empty() {
            return Err("the database superuser needs a password".to_owned());
        }
        // The programs are looked for before anything is made.
        self.tool("initdb")?;
        let folder = self
            .data
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // The folder above the cluster holds the password file: no one else's, not even
        // PostgreSQL's service.
        check_private_folder(folder, &[])?;
        std::fs::create_dir_all(&self.data).map_err(|e| {
            format!(
                "cannot make the database folder {}: {}",
                self.data.display(),
                e.kind()
            )
        })?;
        let pwfile = PwFile::new(folder, superuser_password)?;
        let output = self
            .initdb_command(&pwfile.path)
            .and_then(|mut command| run(&mut command, "initdb"));
        // Gone before anything else happens, whatever initdb did.
        drop(pwfile);
        let output = output?;
        if !output.status.success() {
            return Err(format!(
                "initdb could not make the database in {}: {}",
                self.data.display(),
                last_lines(&output)
            ));
        }
        self.configure()
    }

    /// Checks that the programs setup runs are in `bin`, running neither.
    ///
    /// # Errors
    /// A message naming the one missing.
    pub fn check_programs(&self) -> Result<(), String> {
        self.tool("initdb")?;
        self.tool("pg_ctl")?;
        Ok(())
    }

    /// `initdb` for this cluster, its superuser's password in `pwfile`.
    fn initdb_command(&self, pwfile: &Path) -> Result<Command, String> {
        let mut command = self.tool("initdb")?;
        let mut pwfile_arg = OsString::from("--pwfile=");
        pwfile_arg.push(pg_path(pwfile)?);
        command
            .arg("-D")
            .arg(pg_path(&self.data)?)
            .args(["-U", SUPERUSER])
            .arg(pwfile_arg)
            .args(["--auth=scram-sha-256", "--encoding=UTF8", "--locale=C"]);
        Ok(command)
    }

    /// Adds to `postgresql.conf` (later lines win) the address, the port and no Unix socket.
    fn configure(&self) -> Result<(), String> {
        let conf = self.data.join("postgresql.conf");
        let text = format!(
            "\n# ShareCraft's own PostgreSQL: this computer only, on its own port.\n\
             listen_addresses = '127.0.0.1'\n\
             port = {}\n\
             unix_socket_directories = ''\n",
            self.port
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&conf)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|e| format!("cannot write {}: {}", conf.display(), e.kind()))
    }

    /// Starts the cluster (`pg_ctl start -w`), its server log `postgresql.log` in `data`.
    ///
    /// # Errors
    /// When it does not start within a minute; it is then stopped again if it came up late.
    pub fn start(&self) -> Result<Running, String> {
        let log = pg_path(&self.data)?.join("postgresql.log");
        let mut command = self.tool("pg_ctl")?;
        command
            .args(["start", "-w", "-t", WAIT_SECONDS, "-s", "-D"])
            .arg(pg_path(&self.data)?)
            .arg("-l")
            .arg(&log)
            // The server outlives pg_ctl: it must hold none of this process's output.
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide_window(&mut command);
        let status = command
            .status()
            .map_err(|e| format!("cannot run pg_ctl in {}: {}", self.bin.display(), e.kind()))?;
        if status.success() {
            Ok(Running {
                cluster: Some(self.clone()),
            })
        } else {
            // It may have come up late: stopped again, and said so if that fails too.
            let stopped = match self.stop() {
                Ok(_) => String::new(),
                Err(e) => format!("; and it may still be running: {e}"),
            };
            Err(format!(
                "the database in {} did not start; its log is {}{stopped}",
                self.data.display(),
                self.data.join("postgresql.log").display()
            ))
        }
    }

    /// Whether the cluster runs (`pg_ctl status`).
    ///
    /// # Errors
    /// When `pg_ctl` cannot be run.
    pub fn is_running(&self) -> Result<bool, String> {
        if !self.is_made() {
            return Ok(false);
        }
        let mut command = self.tool("pg_ctl")?;
        command.args(["status", "-D"]).arg(pg_path(&self.data)?);
        Ok(run(&mut command, "pg_ctl")?.status.success())
    }

    /// Stops the cluster if it runs (`pg_ctl stop -m fast`); answers whether it did.
    ///
    /// # Errors
    /// When `pg_ctl` cannot be run or the cluster does not stop within a minute.
    pub fn stop(&self) -> Result<bool, String> {
        if !self.is_running()? {
            return Ok(false);
        }
        let mut command = self.tool("pg_ctl")?;
        command
            .args(["stop", "-m", "fast", "-w", "-t", WAIT_SECONDS, "-s", "-D"])
            .arg(pg_path(&self.data)?);
        let output = run(&mut command, "pg_ctl")?;
        if output.status.success() {
            Ok(true)
        } else {
            Err(format!(
                "the database in {} did not stop: {}",
                self.data.display(),
                last_lines(&output)
            ))
        }
    }

    /// The PostgreSQL program `name` of `bin`, without this process's `PG*` variables or
    /// `DATABASE_URL`, which could send it elsewhere.
    fn tool(&self, name: &str) -> Result<Command, String> {
        let program = self
            .bin
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if !program.is_file() {
            return Err(format!(
                "{} is missing: --pg-bin (or, after the first setup, SHARECRAFT_PG_BIN in the \
                 settings file) must name the bin folder of PostgreSQL",
                program.display()
            ));
        }
        // By its plain path, so that it also finds its own lib and share folders by one.
        let mut command = Command::new(pg_path(&program)?);
        for (key, _) in std::env::vars_os() {
            let key_text = key.to_string_lossy();
            if key_text.starts_with("PG") || key_text == "DATABASE_URL" {
                command.env_remove(&key);
            }
        }
        command.stdin(Stdio::null());
        Ok(command)
    }
}

/// Runs `command`, gathering its output.
fn run(command: &mut Command, name: &str) -> Result<Output, String> {
    hide_window(command);
    command
        .output()
        .map_err(|e| format!("cannot run {name}: {}", e.kind()))
}

/// The last few lines a PostgreSQL program wrote, for an error message.
fn last_lines(output: &Output) -> String {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let shown = lines
        .get(lines.len().saturating_sub(4)..)
        .unwrap_or_default();
    if shown.is_empty() {
        format!("it ended with {}", output.status)
    } else {
        shown.join(" / ")
    }
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    /// `CREATE_NO_WINDOW`: no console window flashes up, and the server is not tied to the
    /// console of whoever ran setup.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut Command) {}

/// A file holding the superuser's password for `initdb --pwfile`, readable only by this user
/// (Unix mode 0600; on Windows by its own access list, [`pwfile_sddl`], inside a folder
/// [`check_private_folder`] passed), deleted when dropped.
struct PwFile {
    path: PathBuf,
}

impl PwFile {
    fn new(folder: &Path, password: &str) -> Result<PwFile, String> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes).map_err(|e| format!("cannot draw a random file name: {e}"))?;
        let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = folder.join(format!(".initdb-{name}.pw"));
        let mut file = create_pwfile(&path)
            .map_err(|e| format!("cannot write in {}: {}", folder.display(), e.kind()))?;
        // From here on the file is deleted however this ends.
        let pwfile = PwFile { path };
        file.write_all(password.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("cannot write in {}: {}", folder.display(), e.kind()))?;
        Ok(pwfile)
    }
}

/// The new password file `path`, readable by this user only (mode 0600).
#[cfg(not(windows))]
fn create_pwfile(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// The permissions of the password file on Windows: SYSTEM and Administrators, and this user
/// reading (final review C2). `initdb` run elevated restarts itself with a restricted token in
/// which Administrators only denies, so it reads the file as this user; what the folder would
/// pass on gives this user nothing there. Owned by Administrators when elevated, otherwise by
/// this user.
#[cfg(windows)]
fn pwfile_sddl(user: &str, elevated: bool) -> String {
    let owner = if elevated { "O:BA" } else { "" };
    format!("{owner}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;{user})")
}

/// The new password file `path`, made with the permissions of [`pwfile_sddl`] from the start.
#[cfg(windows)]
fn create_pwfile(path: &Path) -> std::io::Result<std::fs::File> {
    let user = crate::settings_file::acl_windows::current_user_sid()?;
    let sddl = pwfile_sddl(&user, crate::install_windows::is_elevated());
    crate::install_windows::create_private_file(path, &sddl)
}

impl Drop for PwFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The Windows service the installer runs ShareCraft's own PostgreSQL as; its account
/// (`NT SERVICE\ShareCraftPostgreSQL`) has full control of the cluster's folder.
pub const POSTGRES_SERVICE: &str = "ShareCraftPostgreSQL";

/// On Windows, refuses a folder (or, if it is not made yet, the nearest folder above it that
/// exists) that others can read: setup sets no permissions itself (ruling P5); the installer
/// narrows `C:\ProgramData\ShareCraft`. Besides SYSTEM, Administrators, ShareCraft's service
/// and this user, the accounts of the services `also_allowed` may read it: the cluster's own
/// folder passes [`POSTGRES_SERVICE`] (final review C1). On Unix `initdb` makes the cluster's
/// folder 0700 and the password file is 0600.
///
/// # Errors
/// A message naming the folder and who else may read it.
pub fn check_private_folder(folder: &Path, also_allowed: &[&str]) -> Result<(), String> {
    #[cfg(windows)]
    if let Some(folder) = folder.ancestors().find(|above| above.is_dir()) {
        let mut also = Vec::with_capacity(also_allowed.len());
        for name in also_allowed {
            also.push(
                crate::settings_file::acl_windows::service_sid(name)
                    .map_err(|e| format!("cannot work out the account of service {name}: {e}"))?,
            );
        }
        match crate::settings_file::acl_windows::other_reader(folder, true, &also) {
            Ok(None) => {}
            Ok(Some(who)) => {
                return Err(format!(
                    "the folder {} can be read by {who}: the database and its passwords must be \
                     readable only by the service account and administrators. Nothing was \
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
    let _ = (folder, also_allowed);
    Ok(())
}

/// A password of 32 letters and digits from the operating system's random generator.
///
/// # Errors
/// When the operating system's random generator cannot be read.
pub fn random_password() -> Result<String, String> {
    let mut out = String::with_capacity(32);
    let mut buffer = [0_u8; 64];
    while out.len() < 32 {
        getrandom::fill(&mut buffer)
            .map_err(|e| format!("cannot read the system's random generator: {e}"))?;
        for byte in buffer {
            // 248 is 4 × 62: higher bytes are skipped so every letter is equally likely.
            if byte < 248
                && out.len() < 32
                && let Some(&letter) = ALPHABET.get(usize::from(byte % 62))
            {
                out.push(char::from(letter));
            }
        }
    }
    Ok(out)
}

/// The first port from `from` that nothing listens on at 127.0.0.1.
///
/// # Errors
/// When none of the thousand ports from `from` is free.
pub fn free_port(from: u16) -> Result<u16, String> {
    (from..from.saturating_add(1000))
        .find(|&port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
        .ok_or_else(|| format!("no free port from {from} for the database; give --pg-port"))
}

/// `path` as the PostgreSQL programs can read it: unchanged where its name is plain ASCII; on
/// Windows else its short 8.3 form (the PostgreSQL programs read arguments in the Windows code
/// page), which must then exist and be ASCII.
///
/// # Errors
/// When the path has other letters and no plain short name.
fn pg_path(path: &Path) -> Result<PathBuf, String> {
    let plain = path
        .to_str()
        .is_some_and(|text| text.chars().all(|c| (' '..='~').contains(&c)));
    if plain {
        return Ok(path.to_owned());
    }
    #[cfg(windows)]
    if let Some(short) = short_path(path).filter(|short| {
        short
            .to_str()
            .is_some_and(|text| text.chars().all(|c| (' '..='~').contains(&c)))
    }) {
        return Ok(short);
    }
    Err(format!(
        "the database programs (PostgreSQL) cannot use {}: its name has letters other than \
         plain English ones{}. Choose another folder",
        path.display(),
        if cfg!(windows) {
            " and this drive keeps no short (8.3) name for it"
        } else {
            ""
        }
    ))
}

/// The short 8.3 form of `path`, which must exist.
#[cfg(windows)]
fn short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut buffer = vec![0_u16; 32_768];
    let length = windows_short(&wide, &mut buffer)?;
    buffer.truncate(length);
    Some(PathBuf::from(OsString::from_wide(&buffer)))
}

/// The one unsafe call: `GetShortPathNameW` from the NUL-ended `wide` into `buffer`; the
/// length written, without the NUL.
#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_short(wide: &[u16], buffer: &mut [u16]) -> Option<usize> {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    if wide.last() != Some(&0) {
        return None;
    }
    let capacity = u32::try_from(buffer.len()).ok()?;
    // SAFETY: `wide` is NUL-ended and outlives the call; `buffer` is writable for `capacity`
    // UTF-16 units, the size passed.
    let written = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), capacity) };
    let written = usize::try_from(written).ok()?;
    // 0 is a failure; a number above the buffer's size is the size it would need.
    (written > 0 && written < buffer.len()).then_some(written)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    #[test]
    fn initdb_arguments_hold_no_password() {
        let folder = tempfile::tempdir().unwrap();
        let bin = folder.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let initdb = bin.join(format!("initdb{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&initdb, b"").unwrap();
        let cluster = OwnPostgres {
            bin,
            data: folder.path().join("db"),
            port: 55432,
        };
        let password = "Made-up-superuser-password-42";
        let pwfile = PwFile::new(folder.path(), password).unwrap();
        let command = cluster.initdb_command(&pwfile.path).unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().all(|arg| !arg.contains(password)), "{args:?}");
        assert!(args.contains(&format!("--pwfile={}", pwfile.path.display())));
        for wanted in ["--auth=scram-sha-256", "--encoding=UTF8", "--locale=C"] {
            assert!(args.iter().any(|arg| arg == wanted), "{wanted}");
        }
        assert_eq!(
            std::fs::read_to_string(&pwfile.path).unwrap(),
            format!("{password}\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pwfile.path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Final review C2: whatever the folder passes on, SYSTEM and Administrators, and this
        // user reading, which initdb's restricted token still is.
        #[cfg(windows)]
        {
            let me = crate::settings_file::acl_windows::current_user_sid().unwrap();
            assert_eq!(
                crate::install_windows::dacl_entries(&pwfile.path).unwrap(),
                vec![
                    ("S-1-5-18".to_owned(), 0x001f_01ff, 0),
                    ("S-1-5-32-544".to_owned(), 0x001f_01ff, 0),
                    (me, 0x0012_0089, 0),
                ]
            );
        }
        let path = pwfile.path.clone();
        drop(pwfile);
        assert!(!path.exists(), "the password file is left behind");
    }

    // Final review C1: the cluster's folder, where PostgreSQL's service has full control, passes
    // only when that service is allowed; anyone else still fails it.
    #[cfg(windows)]
    #[test]
    fn the_cluster_folder_may_be_postgres_services() {
        let temp = if Path::new(r"H:\").is_dir() {
            tempfile::tempdir_in(r"H:\").unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        let db = temp.path().join("db");
        std::fs::create_dir(&db).unwrap();
        let me = crate::settings_file::acl_windows::current_user_sid().unwrap();
        let postgres = crate::settings_file::acl_windows::service_sid(POSTGRES_SERVICE).unwrap();
        // The service need not be installed: only its identifier is written.
        let mut sddl = format!(
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})(A;OICI;FA;;;{postgres})"
        );
        crate::install_windows::apply_for_tests(&db, &sddl).unwrap();
        let error = check_private_folder(&db, &[]).unwrap_err();
        assert!(
            error.contains("ShareCraftPostgreSQL") || error.contains(&postgres),
            "{error}"
        );
        check_private_folder(&db, &[POSTGRES_SERVICE]).unwrap();
        sddl.push_str("(A;OICI;FR;;;S-1-5-32-545)");
        crate::install_windows::apply_for_tests(&db, &sddl).unwrap();
        let error = check_private_folder(&db, &[POSTGRES_SERVICE]).unwrap_err();
        assert!(
            error.contains("Users") || error.contains("S-1-5-32-545"),
            "{error}"
        );
    }

    #[test]
    fn random_passwords_differ() {
        let one = random_password().unwrap();
        let two = random_password().unwrap();
        assert_eq!(one.len(), 32);
        assert_ne!(one, two);
    }

    #[test]
    fn plain_paths_are_kept() {
        let path = Path::new("J:/cargo-target/db folder");
        assert_eq!(pg_path(path).unwrap(), path);
    }

    #[test]
    fn missing_program_is_named() {
        let folder = tempfile::tempdir().unwrap();
        let cluster = OwnPostgres {
            bin: folder.path().join("no-such-folder"),
            data: folder.path().join("db"),
            port: 1,
        };
        let error = cluster.init("pw-pw-pw").unwrap_err();
        assert!(error.contains("--pg-bin"), "{error}");
        assert!(
            !cluster.data.exists(),
            "made a folder before finding initdb"
        );
    }
}
