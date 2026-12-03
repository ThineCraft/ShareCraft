//! The write calls of the file-share seam (D153, D156, D157), on a real folder and on the
//! test share.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use common::fake_share::{FakeCall, FakeShare, native};
use server::share::write::{ShareFault, fault_of};
use server::share::{OsFs, Replaced, ShareFs};

fn write_new(fs: &dyn ShareFs, root: &Path, path: &Path, bytes: &[u8]) {
    let mut file = fs.create_new(root, path).unwrap();
    file.write_all(bytes).unwrap();
    file.flush().unwrap();
}

// ---- the real folder -------------------------------------------------------------------------

#[test]
fn create_new_refuses_a_taken_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("taken.txt"), b"theirs").unwrap();

    let error = match OsFs.create_new(root, &root.join("taken.txt")) {
        Ok(_) => panic!("a taken name was written"),
        Err(error) => error,
    };

    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert_eq!(fault_of(&error), ShareFault::NameTaken);
    assert_eq!(fs::read(root.join("taken.txt")).unwrap(), b"theirs");

    write_new(&OsFs, root, &root.join("new.txt"), b"ours");
    assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"ours");
}

#[test]
fn rename_never_replaces() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.txt"), b"a").unwrap();
    fs::write(root.join("b.txt"), b"b").unwrap();

    let error = OsFs
        .rename(root, &root.join("a.txt"), &root.join("b.txt"))
        .unwrap_err();

    assert_eq!(fault_of(&error), ShareFault::NameTaken);
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"a");
    assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"b");

    OsFs.rename(root, &root.join("a.txt"), &root.join("c.txt"))
        .unwrap();
    assert!(!root.join("a.txt").exists());
    assert_eq!(fs::read(root.join("c.txt")).unwrap(), b"a");

    fs::create_dir(root.join("folder")).unwrap();
    fs::write(root.join("folder").join("inside.txt"), b"in").unwrap();
    OsFs.rename(root, &root.join("folder"), &root.join("moved"))
        .unwrap();
    assert_eq!(
        fs::read(root.join("moved").join("inside.txt")).unwrap(),
        b"in"
    );
}

#[test]
fn replace_keeps_the_old_file_as_the_backup() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("report.docx"), b"old").unwrap();
    fs::create_dir(root.join(".sharecraft-bin")).unwrap();
    write_new(&OsFs, root, &root.join(".sharecraft-tmp-1"), b"new");

    let replaced = OsFs
        .replace(
            root,
            &root.join("report.docx"),
            &root.join(".sharecraft-tmp-1"),
            &root.join(".sharecraft-bin").join("report.docx"),
        )
        .unwrap();

    assert!(matches!(
        replaced,
        Replaced::WithBackup | Replaced::TwoRenames
    ));
    assert_eq!(fs::read(root.join("report.docx")).unwrap(), b"new");
    assert_eq!(
        fs::read(root.join(".sharecraft-bin").join("report.docx")).unwrap(),
        b"old"
    );
    assert!(!root.join(".sharecraft-tmp-1").exists());
}

#[test]
fn a_path_through_a_link_out_of_the_root_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = dir.path();
    let link = root.join("escape");
    if !link_folder(outside.path(), &link) {
        eprintln!("skipping: no folder link could be made without admin rights");
        return;
    }

    let target = link.join("planted.txt");
    let create = match OsFs.create_new(root, &target) {
        Ok(_) => panic!("a file was made outside the root"),
        Err(error) => error,
    };
    let dir_error = OsFs.create_dir(root, &link.join("planted")).unwrap_err();
    let dots = OsFs
        .create_dir(root, &root.join("..").join("planted"))
        .unwrap_err();

    assert_eq!(fault_of(&create), ShareFault::Escape);
    assert_eq!(fault_of(&dir_error), ShareFault::Escape);
    assert_eq!(fault_of(&dots), ShareFault::Escape);
    assert!(!outside.path().join("planted.txt").exists());
    assert!(!outside.path().join("planted").exists());
}

#[cfg(windows)]
fn link_folder(target: &Path, link: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(unix)]
fn link_folder(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
#[test]
fn a_file_held_open_without_delete_sharing_is_locked() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("open.xlsx"), b"open").unwrap();
    fs::create_dir(root.join(".sharecraft-bin")).unwrap();
    write_new(&OsFs, root, &root.join(".sharecraft-tmp-2"), b"new");
    // FILE_SHARE_READ only, as Excel holds a workbook.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root.join("open.xlsx"))
        .unwrap();

    let renamed = OsFs
        .rename(root, &root.join("open.xlsx"), &root.join("moved.xlsx"))
        .unwrap_err();
    let removed = OsFs.remove_file(root, &root.join("open.xlsx")).unwrap_err();
    let replaced = OsFs
        .replace(
            root,
            &root.join("open.xlsx"),
            &root.join(".sharecraft-tmp-2"),
            &root.join(".sharecraft-bin").join("open.xlsx"),
        )
        .unwrap_err();

    assert_eq!(fault_of(&renamed), ShareFault::Locked);
    assert_eq!(fault_of(&removed), ShareFault::Locked);
    assert_eq!(fault_of(&replaced), ShareFault::Locked);
    drop(held);
    assert_eq!(fs::read(root.join("open.xlsx")).unwrap(), b"open");
    assert_eq!(fs::read(root.join(".sharecraft-tmp-2")).unwrap(), b"new");
}

#[test]
fn set_hidden_marks_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    OsFs.create_dir(root, &root.join(".sharecraft-bin"))
        .unwrap();

    OsFs.set_hidden(root, &root.join(".sharecraft-bin"))
        .unwrap();

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let attributes = fs::metadata(root.join(".sharecraft-bin"))
            .unwrap()
            .file_attributes();
        assert_eq!(attributes & 2, 2, "the Hidden attribute is set");
    }
    assert!(root.join(".sharecraft-bin").is_dir());
}

#[test]
fn removes_a_file_and_an_empty_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("empty")).unwrap();
    fs::create_dir(root.join("full")).unwrap();
    fs::write(root.join("full").join("one.txt"), b"1").unwrap();

    OsFs.remove_file(root, &root.join("full").join("one.txt"))
        .unwrap();
    OsFs.remove_dir(root, &root.join("empty")).unwrap();

    assert!(!root.join("empty").exists());
    assert!(!root.join("full").join("one.txt").exists());
    let gone = OsFs
        .remove_file(root, &root.join("nothing.txt"))
        .unwrap_err();
    assert_eq!(fault_of(&gone), ShareFault::Gone);
}

// ---- the test share --------------------------------------------------------------------------

fn fake() -> (FakeShare, std::path::PathBuf) {
    let share = FakeShare::new(&native(r"C:\share"));
    share.mkdir("docs");
    share.put("docs/a.txt", b"a");
    let root = share.root();
    (share, root)
}

fn at(root: &Path, relative: &str) -> std::path::PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, name| path.join(name))
}

#[test]
fn the_fake_records_calls_in_order() {
    let (share, root) = fake();

    ShareFs::create_dir(&share, &root, &at(&root, ".sharecraft-bin")).unwrap();
    ShareFs::set_hidden(&share, &root, &at(&root, ".sharecraft-bin")).unwrap();
    write_new(
        &share,
        &root,
        &at(&root, "docs/.sharecraft-tmp-1"),
        b"new a",
    );
    ShareFs::replace(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/.sharecraft-tmp-1"),
        &at(&root, ".sharecraft-bin/a.txt"),
    )
    .unwrap();
    ShareFs::rename(&share, &root, &at(&root, "docs"), &at(&root, "papers")).unwrap();
    ShareFs::remove_file(&share, &root, &at(&root, ".sharecraft-bin/a.txt")).unwrap();
    ShareFs::remove_dir(&share, &root, &at(&root, ".sharecraft-bin")).unwrap();

    assert_eq!(
        share.calls(),
        vec![
            FakeCall::CreateDir(".sharecraft-bin".into()),
            FakeCall::SetHidden(".sharecraft-bin".into()),
            FakeCall::CreateNew("docs/.sharecraft-tmp-1".into()),
            FakeCall::Replace {
                target: "docs/a.txt".into(),
                backup: ".sharecraft-bin/a.txt".into(),
            },
            FakeCall::Rename("docs".into(), "papers".into()),
            FakeCall::RemoveFile(".sharecraft-bin/a.txt".into()),
            FakeCall::RemoveDir(".sharecraft-bin".into()),
        ]
    );
    assert_eq!(share.bytes("papers/a.txt").unwrap(), b"new a");
    assert_eq!(share.paths(), vec!["papers", "papers/a.txt"]);
}

#[test]
fn a_locked_file_is_not_replaced_renamed_or_removed() {
    let (share, root) = fake();
    share.lock("docs/a.txt");
    write_new(&share, &root, &at(&root, "docs/.sharecraft-tmp-1"), b"new");

    let replaced = ShareFs::replace(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/.sharecraft-tmp-1"),
        &at(&root, "docs/backup.txt"),
    )
    .unwrap_err();
    let renamed = ShareFs::rename(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/b.txt"),
    )
    .unwrap_err();
    let folder =
        ShareFs::rename(&share, &root, &at(&root, "docs"), &at(&root, "papers")).unwrap_err();
    let removed = ShareFs::remove_file(&share, &root, &at(&root, "docs/a.txt")).unwrap_err();

    for error in [&replaced, &renamed, &folder, &removed] {
        assert_eq!(fault_of(error), ShareFault::Locked);
    }
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"a");
    share.unlock("docs/a.txt");
    ShareFs::remove_file(&share, &root, &at(&root, "docs/a.txt")).unwrap();
}

#[test]
fn denied_writes_are_refused_and_reads_go_on() {
    let (share, root) = fake();
    share.deny_writes("docs");

    let error = match ShareFs::create_new(&share, &root, &at(&root, "docs/b.txt")) {
        Ok(_) => panic!("a denied folder was written"),
        Err(error) => error,
    };

    assert_eq!(fault_of(&error), ShareFault::Denied);
    assert!(ShareFs::open(&share, &root, &at(&root, "docs/a.txt")).is_ok());
    ShareFs::create_dir(&share, &root, &at(&root, "other")).unwrap();
}

#[test]
fn a_full_share_refuses_every_write() {
    let (share, root) = fake();
    share.fill(true);

    let error = ShareFs::create_dir(&share, &root, &at(&root, "new")).unwrap_err();

    assert_eq!(fault_of(&error), ShareFault::Full);
    share.fill(false);
    ShareFs::create_dir(&share, &root, &at(&root, "new")).unwrap();
}

#[test]
fn the_share_goes_offline_after_the_given_calls() {
    let (share, root) = fake();
    share.go_offline_after(1);

    ShareFs::create_dir(&share, &root, &at(&root, "one")).unwrap();
    let error = ShareFs::create_dir(&share, &root, &at(&root, "two")).unwrap_err();

    assert_eq!(fault_of(&error), ShareFault::Offline);
}

#[test]
fn a_short_or_corrupt_temporary_file_is_spoilt_once() {
    let (share, root) = fake();
    share.short_temp_next();
    write_new(&share, &root, &at(&root, ".sharecraft-tmp-1"), b"abc");
    share.corrupt_temp_next();
    write_new(&share, &root, &at(&root, ".sharecraft-tmp-2"), b"abc");
    write_new(&share, &root, &at(&root, ".sharecraft-tmp-3"), b"abc");

    assert_eq!(share.bytes(".sharecraft-tmp-1").unwrap(), b"ab");
    assert_ne!(share.bytes(".sharecraft-tmp-2").unwrap(), b"abc");
    assert_eq!(share.bytes(".sharecraft-tmp-2").unwrap().len(), 3);
    assert_eq!(share.bytes(".sharecraft-tmp-3").unwrap(), b"abc");
}

#[test]
fn someone_takes_the_name_first() {
    let (share, root) = fake();
    share.take_name_before_rename("docs/b.txt");

    let error = ShareFs::rename(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/b.txt"),
    )
    .unwrap_err();

    assert_eq!(fault_of(&error), ShareFault::NameTaken);
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"a");
    assert!(share.exists("docs/b.txt"));
}

#[test]
fn a_rename_refuses_a_name_that_differs_only_in_case() {
    let (share, root) = fake();
    share.put("docs/B.txt", b"b");

    let error = ShareFs::rename(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/b.txt"),
    )
    .unwrap_err();
    assert_eq!(fault_of(&error), ShareFault::NameTaken);

    ShareFs::rename(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/A.txt"),
    )
    .unwrap();
    assert!(share.exists("docs/A.txt"));
}

#[test]
fn someone_changes_the_file_just_before_the_replace() {
    let (share, root) = fake();
    share.change_before_replace("docs/a.txt", b"theirs");
    write_new(&share, &root, &at(&root, "docs/.sharecraft-tmp-1"), b"ours");

    ShareFs::replace(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/.sharecraft-tmp-1"),
        &at(&root, "docs/backup.txt"),
    )
    .unwrap();

    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"ours");
    assert_eq!(share.bytes("docs/backup.txt").unwrap(), b"theirs");
}

#[test]
fn a_share_without_replace_answers_unsupported() {
    let (share, root) = fake();
    share.no_replace_file();
    write_new(&share, &root, &at(&root, "docs/.sharecraft-tmp-1"), b"ours");

    let error = ShareFs::replace(
        &share,
        &root,
        &at(&root, "docs/a.txt"),
        &at(&root, "docs/.sharecraft-tmp-1"),
        &at(&root, "docs/backup.txt"),
    )
    .unwrap_err();

    assert_eq!(fault_of(&error), ShareFault::Unsupported);
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"a");
}

#[test]
fn the_fake_refuses_a_link_out_of_the_root() {
    let share = FakeShare::new(&native(r"C:\share"));
    share.mkdir(&native(r"C:\outside"));
    share.link("escape", &native(r"C:\outside"));
    let root = share.root();

    let error = ShareFs::create_dir(&share, &root, &at(&root, "escape/planted")).unwrap_err();

    assert_eq!(fault_of(&error), ShareFault::Escape);
}

#[test]
fn faults_have_shared_meanings() {
    let kinds = [
        (ErrorKind::PermissionDenied, ShareFault::Denied),
        (ErrorKind::StorageFull, ShareFault::Full),
        (ErrorKind::ResourceBusy, ShareFault::Locked),
        (ErrorKind::AlreadyExists, ShareFault::NameTaken),
        (ErrorKind::NotFound, ShareFault::Gone),
        (ErrorKind::ConnectionAborted, ShareFault::Offline),
        (ErrorKind::Unsupported, ShareFault::Unsupported),
    ];
    for (kind, fault) in kinds {
        assert_eq!(fault_of(&std::io::Error::new(kind, "x")), fault);
    }
    assert!(matches!(
        fault_of(&std::io::Error::other("strange")),
        ShareFault::Other(_)
    ));
    #[cfg(windows)]
    {
        assert_eq!(
            fault_of(&std::io::Error::from_raw_os_error(32)),
            ShareFault::Locked
        );
        assert_eq!(
            fault_of(&std::io::Error::from_raw_os_error(112)),
            ShareFault::Full
        );
        assert_eq!(
            fault_of(&std::io::Error::from_raw_os_error(64)),
            ShareFault::Offline
        );
    }
}
