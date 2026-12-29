//! The settings file named by `--settings`: how it is read, and who may be able to read it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};

use server::settings_file::{SettingsFileError, check_private, load, other_reader};
use tempfile::TempDir;

/// A new file holding `text` that only its owner (and, on Windows, the system and
/// administrators) can read, whatever the temporary folder lets others do.
fn private_file(text: &str) -> (TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("sharecraft.env");
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    set_mode(&path, 0o600);
    #[cfg(windows)]
    {
        let user = format!("*{}:F", current_user_sid());
        icacls(
            &path,
            &[
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:F",
                "*S-1-5-32-544:F",
                &user,
            ],
        );
    }
    (folder, path)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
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

/// The account's name as this Windows, in its language, has it.
#[cfg(windows)]
fn account_name(sid: &str) -> String {
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         ([Security.Principal.SecurityIdentifier]'{sid}')\
         .Translate([Security.Principal.NTAccount]).Value"
    );
    let done = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    assert!(done.status.success(), "cannot name {sid}: {done:?}");
    String::from_utf8_lossy(&done.stdout).trim().to_owned()
}

/// Who `check_private` says can read or owns `path`, which it must refuse.
#[cfg(windows)]
fn refused_for(path: &Path) -> String {
    match check_private(path) {
        Err(SettingsFileError::ReadableByOthers { who, .. }) => who,
        other => panic!("expected ReadableByOthers, got {other:?}"),
    }
}

#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
    let done = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "icacls failed: {done:?}");
}

#[test]
fn load_reads_crlf_bom_comments_and_blanks() {
    let (_folder, path) = private_file("\u{feff}# c\r\n\r\nSHARECRAFT_X_TEST=one\r\n");
    load(&path).unwrap();
    assert_eq!(std::env::var("SHARECRAFT_X_TEST").unwrap(), "one");
}

#[test]
fn load_keeps_variables_already_set() {
    // Setting a variable directly is unsafe code; a first file sets it instead.
    let (_first_folder, first) = private_file("SHARECRAFT_Y_TEST=env\n");
    load(&first).unwrap();
    let (_folder, path) = private_file("SHARECRAFT_Y_TEST=file\n");
    load(&path).unwrap();
    assert_eq!(std::env::var("SHARECRAFT_Y_TEST").unwrap(), "env");
}

#[test]
fn malformed_line_names_line_not_contents() {
    let (_folder, path) = private_file("SHARECRAFT_Z_TEST=1\nSECRET pw=hunter2\n");
    let error = load(&path).unwrap_err();
    assert!(
        matches!(error, SettingsFileError::Malformed { line: 2, .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("line 2"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
    assert!(!format!("{error:?}").contains("hunter2"));
}

#[test]
fn missing_file_is_named() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("not-there.env");
    let error = load(&path).unwrap_err();
    assert!(
        matches!(&error, SettingsFileError::Missing(named) if *named == path),
        "{error:?}"
    );
    assert!(error.to_string().contains(&path.display().to_string()));
}

#[cfg(unix)]
#[test]
fn mode_0644_refused_0640_and_0600_accepted() {
    use std::os::unix::fs::MetadataExt;
    let (_folder, path) = private_file("");
    set_mode(&path, 0o644);
    let error = check_private(&path).unwrap_err();
    assert!(
        matches!(&error, SettingsFileError::ReadableByOthers { who, .. } if who.contains("0644")),
        "{error:?}"
    );
    set_mode(&path, 0o600);
    check_private(&path).unwrap();
    // The group may read only if it is root's or ShareCraft's.
    set_mode(&path, 0o640);
    let gid = std::fs::metadata(&path).unwrap().gid();
    let groups = std::fs::read_to_string("/etc/group").unwrap();
    let service = groups.lines().any(|line| {
        line.starts_with("sharecraft:") && line.split(':').nth(2) == Some(&gid.to_string())
    });
    assert_eq!(check_private(&path).is_ok(), gid == 0 || service);
}

#[cfg(windows)]
#[test]
fn file_readable_by_everyone_refused() {
    let (_folder, path) = private_file("SHARECRAFT_E_TEST=1\n");
    icacls(&path, &["/grant", "*S-1-1-0:R"]);
    let error = load(&path).unwrap_err();
    let everyone = account_name("S-1-1-0");
    assert!(
        matches!(&error, SettingsFileError::ReadableByOthers { who, .. } if *who == everyone),
        "{error:?}"
    );
    assert!(std::env::var("SHARECRAFT_E_TEST").is_err());
}

#[cfg(windows)]
#[test]
fn file_readable_by_users_refused() {
    let (_folder, path) = private_file("");
    icacls(&path, &["/grant", "*S-1-5-32-545:R"]);
    assert_eq!(refused_for(&path), account_name("S-1-5-32-545"));
}

#[cfg(windows)]
#[test]
fn file_readable_by_all_services_or_another_service_refused() {
    let (_folder, path) = private_file("");
    icacls(&path, &["/grant", "*S-1-5-80-0:R"]);
    assert_eq!(refused_for(&path), account_name("S-1-5-80-0"));
    // The print spooler's service.
    let spooler = "S-1-5-80-3951239711-1671533544-1416304335-3763227691-3930497994";
    let (_folder, path) = private_file("");
    icacls(&path, &["/grant", &format!("*{spooler}:R")]);
    refused_for(&path);
}

#[cfg(windows)]
#[test]
fn file_readable_by_the_sharecraft_service_accepted() {
    let (_folder, path) = private_file("");
    // icacls refuses an account Windows cannot name yet, as before the service is installed.
    let script = format!(
        "$rule = New-Object Security.AccessControl.FileSystemAccessRule(\
         [Security.Principal.SecurityIdentifier]\
         'S-1-5-80-2938993308-571709103-31469388-2116614626-620034349', 'Read', 'Allow'); \
         $list = [IO.File]::GetAccessControl('{0}'); $list.AddAccessRule($rule); \
         [IO.File]::SetAccessControl('{0}', $list)",
        path.display().to_string().replace('\'', "''")
    );
    let done = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    assert!(done.status.success(), "cannot grant the service: {done:?}");
    check_private(&path).unwrap();
}

#[cfg(windows)]
#[test]
fn permission_to_change_permissions_or_owner_counts_as_reading() {
    for right in ["WDAC", "WO"] {
        let (_folder, path) = private_file("");
        icacls(&path, &["/grant", &format!("*S-1-1-0:({right})")]);
        assert_eq!(refused_for(&path), account_name("S-1-1-0"), "{right}");
    }
}

#[cfg(windows)]
#[test]
fn file_owned_by_others_refused() {
    let (_folder, path) = private_file("");
    let done = std::process::Command::new("icacls")
        .arg(&path)
        .args(["/setowner", "*S-1-5-32-545"])
        .output()
        .unwrap();
    if !done.status.success() {
        println!("skipped: giving a file another owner needs an administrator");
        return;
    }
    assert_eq!(refused_for(&path), account_name("S-1-5-32-545"));
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn remove_access_list(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `name` is NUL-terminated and lives through the call; a null access list is what
    // is being set, and nothing else is.
    let code = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(code, 0);
}

#[cfg(windows)]
#[test]
fn file_without_an_access_list_refused() {
    let (_folder, path) = private_file("");
    remove_access_list(&path);
    assert_eq!(refused_for(&path), "Everyone");
}

#[cfg(windows)]
#[test]
fn file_with_only_owner_system_admins_accepted() {
    let (_folder, path) = private_file("");
    check_private(&path).unwrap();
}

/// A new folder that only its owner (and, on Windows, the system and administrators) can open,
/// with what it holds inheriting the same.
fn private_folder() -> (TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("tls");
    std::fs::create_dir(&path).unwrap();
    #[cfg(unix)]
    set_mode(&path, 0o700);
    #[cfg(windows)]
    {
        let user = format!("*{}:(OI)(CI)F", current_user_sid());
        icacls(
            &path,
            &[
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                &user,
            ],
        );
    }
    (parent, path)
}

#[test]
fn private_folder_accepted() {
    let (_parent, path) = private_folder();
    assert_eq!(other_reader(&path).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn folder_others_can_open_refused() {
    let (_parent, path) = private_folder();
    set_mode(&path, 0o755);
    let who = other_reader(&path).unwrap().unwrap();
    assert!(who.contains("others"), "{who}");
}

#[cfg(windows)]
#[test]
fn folder_readable_by_everyone_refused() {
    let (_parent, path) = private_folder();
    icacls(&path, &["/grant", "*S-1-1-0:R"]);
    assert_eq!(other_reader(&path).unwrap(), Some(account_name("S-1-1-0")));
}

// An entry only the folder's files inherit still lets Users read the files made there later.
#[cfg(windows)]
#[test]
fn folder_whose_new_files_users_could_read_refused() {
    let (_parent, path) = private_folder();
    icacls(&path, &["/grant", "*S-1-5-32-545:(OI)(IO)R"]);
    assert_eq!(
        other_reader(&path).unwrap(),
        Some(account_name("S-1-5-32-545"))
    );
}
