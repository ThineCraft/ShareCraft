//! The settings file named by `--settings`: how it is read, and who may be able to read it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};

use server::settings_file::{SettingsFileError, check_private, load};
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
        let user = format!("{}:F", std::env::var("USERNAME").unwrap());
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
    let (_folder, path) = private_file("");
    set_mode(&path, 0o644);
    let error = check_private(&path).unwrap_err();
    assert!(
        matches!(&error, SettingsFileError::ReadableByOthers { who, .. } if who.contains("0644")),
        "{error:?}"
    );
    for mode in [0o640, 0o600] {
        set_mode(&path, mode);
        check_private(&path).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn file_readable_by_everyone_refused() {
    let (_folder, path) = private_file("SHARECRAFT_E_TEST=1\n");
    icacls(&path, &["/grant", "*S-1-1-0:R"]);
    let error = load(&path).unwrap_err();
    assert!(
        matches!(&error, SettingsFileError::ReadableByOthers { who, .. } if who == "Everyone"),
        "{error:?}"
    );
    assert!(std::env::var("SHARECRAFT_E_TEST").is_err());
}

#[cfg(windows)]
#[test]
fn file_readable_by_users_refused() {
    let (_folder, path) = private_file("");
    icacls(&path, &["/grant", "*S-1-5-32-545:R"]);
    let error = check_private(&path).unwrap_err();
    assert!(
        matches!(&error, SettingsFileError::ReadableByOthers { who, .. } if who == "BUILTIN\\Users"),
        "{error:?}"
    );
}

#[cfg(windows)]
#[test]
fn file_with_only_owner_system_admins_accepted() {
    let (_folder, path) = private_file("");
    check_private(&path).unwrap();
}
