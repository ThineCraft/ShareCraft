//! Every step ShareCraft takes on a file share (D155, D156, D157, D158, D162), on the test
//! share.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use collab_core::ids::NodeId;
use common::fake_share::{FakeCall, FakeShare, native};
use server::share::write::{
    BIN, ShareBase, ShareConn, ShareFault, from_bin, is_ours, make_dir, purge_held, rename,
    sweep_holding, sweep_temps, to_bin, write_check, write_content,
};
use sha2::{Digest, Sha256};
use time::{Date, Month};
use uuid::Uuid;

fn share() -> FakeShare {
    let share = FakeShare::new(&native(r"C:\share"));
    share.mkdir("docs");
    share.put_at("docs/a.txt", b"share's a", 5);
    share
}

fn conn(share: &FakeShare) -> ShareConn {
    ShareConn {
        library: NodeId(Uuid::new_v4()),
        root: share.root(),
        fs: Arc::new(share.clone()),
    }
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Held {
    _dir: tempfile::TempDir,
    path: PathBuf,
    sha: String,
    size: u64,
}

fn held(bytes: &[u8]) -> Held {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blob");
    std::fs::write(&path, bytes).unwrap();
    Held {
        _dir: dir,
        path,
        sha: sha(bytes),
        size: bytes.len() as u64,
    }
}

fn today() -> Date {
    Date::from_calendar_date(2026, Month::December, 2).unwrap()
}

fn base_of_a() -> ShareBase {
    ShareBase {
        size: 9,
        modified_ns: 5,
        sha256: Some(sha(b"share's a")),
    }
}

fn no_temps(share: &FakeShare) -> bool {
    share
        .paths()
        .iter()
        .all(|path| !path.contains(".sharecraft-tmp-"))
}

#[tokio::test]
async fn a_new_file_is_reserved_then_replaced() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new file");

    let written = write_content(
        &c,
        "docs/new.txt",
        &file.path,
        &file.sha,
        file.size,
        None,
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap();

    let kinds: Vec<FakeCall> = share
        .calls()
        .into_iter()
        .filter(|call| matches!(call, FakeCall::CreateNew(_) | FakeCall::Replace { .. }))
        .collect();
    assert_eq!(kinds.len(), 3);
    assert!(matches!(&kinds[0], FakeCall::CreateNew(p) if p.starts_with("docs/.sharecraft-tmp-")));
    assert_eq!(kinds[1], FakeCall::CreateNew("docs/new.txt".into()));
    assert!(matches!(&kinds[2], FakeCall::Replace { target, .. } if target == "docs/new.txt"));
    assert_eq!(share.bytes("docs/new.txt").unwrap(), b"new file");
    assert_eq!(written.size, 8);
    assert_eq!(written.covered, None);
    assert!(no_temps(&share));
    assert!(
        share.paths().iter().all(|p| !p.contains("covered/")),
        "the empty reservation is not kept: {:?}",
        share.paths()
    );
}

#[tokio::test]
async fn a_short_temp_is_removed_and_refused() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new a");
    share.short_temp_next();

    let fault = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap_err();

    assert!(matches!(fault, ShareFault::Other(_)));
    assert!(no_temps(&share));
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"share's a");
}

#[tokio::test]
async fn a_corrupt_temp_is_removed_and_refused() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new a");
    share.corrupt_temp_next();

    let fault = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap_err();

    assert!(matches!(fault, ShareFault::Other(_)));
    assert!(no_temps(&share));
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"share's a");
}

#[tokio::test]
async fn an_unchanged_target_leaves_no_backup() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new a");

    let written = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap();

    assert_eq!(written.covered, None);
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
    assert_eq!(share.paths(), vec![".sharecraft-bin", "docs", "docs/a.txt"]);
}

#[tokio::test]
async fn the_same_content_at_another_time_counts_as_unchanged() {
    let share = share();
    share.put_at("docs/a.txt", b"share's a", 99);
    let c = conn(&share);
    let file = held(b"new a");

    let written = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap();

    assert_eq!(written.covered, None);
}

#[tokio::test]
async fn a_changed_target_is_kept_as_covered() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new a");
    let entry = Uuid::new_v4();
    share.change_before_replace("docs/a.txt", b"someone's edit");

    let written = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        entry,
        today(),
    )
    .await
    .unwrap();

    let covered = written.covered.unwrap();
    assert_eq!(
        covered,
        format!(
            ".sharecraft-bin/covered/2026-12-02/{}/a.txt",
            entry.simple()
        )
    );
    assert_eq!(share.bytes(&covered).unwrap(), b"someone's edit");
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
}

#[tokio::test]
async fn a_name_taken_meanwhile_is_name_taken() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new");
    share.take_name_before_rename("docs/new.txt");

    let fault = write_content(
        &c,
        "docs/new.txt",
        &file.path,
        &file.sha,
        file.size,
        None,
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap_err();

    assert_eq!(fault, ShareFault::NameTaken);
    assert_eq!(share.bytes("docs/new.txt").unwrap(), b"someone else's");
    assert!(no_temps(&share));
}

#[tokio::test]
async fn without_replace_file_two_renames_are_used() {
    let share = share();
    share.no_replace_file();
    let c = conn(&share);
    let file = held(b"new a");

    write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap();

    let renames = share
        .calls()
        .into_iter()
        .filter(|call| matches!(call, FakeCall::Rename(..)))
        .count();
    assert_eq!(renames, 2);
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
    assert!(no_temps(&share));
}

#[tokio::test]
async fn a_locked_target_is_locked_and_untouched() {
    let share = share();
    share.lock("docs/a.txt");
    let c = conn(&share);
    let file = held(b"new a");

    let fault = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap_err();

    assert_eq!(fault, ShareFault::Locked);
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"share's a");
    assert!(no_temps(&share));
}

#[tokio::test]
async fn a_file_gone_from_the_share_is_made_again() {
    let share = share();
    share.remove("docs/a.txt");
    let c = conn(&share);
    let file = held(b"new a");

    let written = write_content(
        &c,
        "docs/a.txt",
        &file.path,
        &file.sha,
        file.size,
        Some(&base_of_a()),
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap();

    assert!(written.recreated);
    assert_eq!(written.covered, None);
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
}

#[tokio::test]
async fn write_check_leaves_only_the_holding_folder() {
    let share = FakeShare::new(&native(r"C:\share"));
    let c = conn(&share);

    write_check(&c).await.unwrap();

    assert_eq!(share.paths(), vec![".sharecraft-bin"]);
    assert_eq!(share.attributes(".sharecraft-bin").unwrap() & 2, 2);
    let calls = share.calls();
    assert!(calls.contains(&FakeCall::SetHidden(".sharecraft-bin".into())));
    let checks: HashSet<String> = calls
        .iter()
        .map(|call| call.path().to_owned())
        .filter(|path| path.starts_with(".sharecraft-write-check-"))
        .collect();
    assert_eq!(checks.len(), 2, "two check names: {calls:?}");
    assert!(checks.iter().all(|name| is_ours(name)));
}

#[tokio::test]
async fn a_write_check_on_a_read_only_share_is_denied() {
    let share = FakeShare::new(&native(r"C:\share"));
    share.deny_writes(&native(r"C:\share"));
    let c = conn(&share);

    assert_eq!(write_check(&c).await.unwrap_err(), ShareFault::Denied);
    assert!(share.paths().is_empty());
}

#[tokio::test]
async fn a_write_through_a_link_out_of_the_root_is_refused() {
    let share = share();
    share.mkdir(&native(r"C:\outside"));
    share.link("docs/escape", &native(r"C:\outside"));
    let c = conn(&share);
    let file = held(b"planted");

    let fault = write_content(
        &c,
        "docs/escape/planted.txt",
        &file.path,
        &file.sha,
        file.size,
        None,
        Uuid::new_v4(),
        today(),
    )
    .await
    .unwrap_err();
    let dir = make_dir(&c, "docs/escape/planted").await.unwrap_err();
    let moved = rename(&c, "docs/a.txt", "docs/escape/a.txt")
        .await
        .unwrap_err();

    assert_eq!(fault, ShareFault::Escape);
    assert_eq!(dir, ShareFault::Escape);
    assert_eq!(moved, ShareFault::Escape);
    assert!(!share.exists(&native(r"C:\outside\planted.txt")));
    assert!(!share.exists(&native(r"C:\outside\planted")));
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"share's a");
}

#[tokio::test]
async fn make_dir_and_rename_build_the_tree() {
    let share = share();
    let c = conn(&share);

    make_dir(&c, "docs").await.unwrap();
    make_dir(&c, "new/deeper").await.unwrap();
    rename(&c, "docs/a.txt", "moved/here/a.txt").await.unwrap();
    share.put("docs/b.txt", b"b");
    let taken = rename(&c, "docs/b.txt", "moved/here/a.txt")
        .await
        .unwrap_err();
    let file_in_the_way = make_dir(&c, "docs/b.txt").await.unwrap_err();

    assert!(share.exists("new/deeper"));
    assert_eq!(share.bytes("moved/here/a.txt").unwrap(), b"share's a");
    assert_eq!(taken, ShareFault::NameTaken);
    assert_eq!(file_in_the_way, ShareFault::NameTaken);
}

#[tokio::test]
async fn to_bin_and_from_bin_round_trip() {
    let share = share();
    let c = conn(&share);
    let entry = Uuid::new_v4();

    let held = to_bin(&c, "docs", entry, today()).await.unwrap();

    assert_eq!(
        held,
        format!(".sharecraft-bin/deleted/2026-12-02/{}/docs", entry.simple())
    );
    assert!(!share.exists("docs"));
    assert_eq!(share.bytes(&format!("{held}/a.txt")).unwrap(), b"share's a");

    from_bin(&c, &held, "restored/docs").await.unwrap();

    assert_eq!(share.bytes("restored/docs/a.txt").unwrap(), b"share's a");
    assert!(!share.exists(&held));
    assert!(
        !share.exists(".sharecraft-bin/deleted/2026-12-02"),
        "empty holding folders go: {:?}",
        share.paths()
    );
}

#[tokio::test]
async fn purge_held_removes_the_item_and_its_empty_folders() {
    let share = share();
    let c = conn(&share);
    let held = to_bin(&c, "docs", Uuid::new_v4(), today()).await.unwrap();

    purge_held(&c, &held).await.unwrap();
    purge_held(&c, &held).await.unwrap();

    assert_eq!(share.paths(), vec![".sharecraft-bin"]);
    assert_eq!(
        purge_held(&c, "docs").await.unwrap_err(),
        ShareFault::Escape,
        "only held items are purged"
    );
}

#[tokio::test]
async fn sweep_temps_removes_only_old_ours() {
    let share = share();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let now = i64::try_from(now).unwrap();
    share.put_at("docs/.sharecraft-tmp-old", b"x", 5);
    share.put_at(".sharecraft-write-check-old.tmp", b"x", 5);
    share.put_at("docs/.sharecraft-tmp-new", b"x", now);
    share.put_at("docs/someone's.tmp", b"x", 5);
    share.put_at(
        ".sharecraft-bin/covered/2026-12-01/e/.sharecraft-tmp-held",
        b"x",
        5,
    );
    let c = conn(&share);

    let removed = sweep_temps(&c, Duration::from_secs(30 * 60)).await;

    assert_eq!(removed, 2);
    assert!(!share.exists("docs/.sharecraft-tmp-old"));
    assert!(!share.exists(".sharecraft-write-check-old.tmp"));
    assert!(share.exists("docs/.sharecraft-tmp-new"));
    assert!(share.exists("docs/someone's.tmp"));
    assert!(share.exists(".sharecraft-bin/covered/2026-12-01/e/.sharecraft-tmp-held"));
}

#[tokio::test]
async fn sweep_holding_spares_what_is_kept() {
    let share = share();
    share.put(".sharecraft-bin/deleted/2020-01-01/e1/old.txt", b"old");
    share.put(".sharecraft-bin/deleted/2020-01-01/e2/kept.txt", b"kept");
    share.put(
        ".sharecraft-bin/covered/2020-01-01/e3/covered.txt",
        b"covered",
    );
    let recent = time::OffsetDateTime::now_utc().date();
    share.put(
        &format!(".sharecraft-bin/deleted/{recent}/e4/recent.txt"),
        b"recent",
    );
    share.put("2020-01-01/e5/outside.txt", b"outside");
    let c = conn(&share);
    let keep: HashSet<String> =
        [".sharecraft-bin/deleted/2020-01-01/e2/kept.txt".to_owned()].into();

    let cutoff = recent - time::Duration::days(94);
    let removed = sweep_holding(&c, cutoff, &keep).await;

    assert_eq!(removed, 2);
    assert!(!share.exists(".sharecraft-bin/deleted/2020-01-01/e1"));
    assert!(!share.exists(".sharecraft-bin/covered/2020-01-01"));
    assert!(share.exists(".sharecraft-bin/deleted/2020-01-01/e2/kept.txt"));
    assert!(share.exists(&format!(".sharecraft-bin/deleted/{recent}/e4/recent.txt")));
    assert!(share.exists("2020-01-01/e5/outside.txt"));
    assert!(share.exists("docs/a.txt"));
}

#[test]
fn our_names_are_ours() {
    assert!(is_ours(BIN));
    assert!(is_ours(".SHARECRAFT-BIN"));
    assert!(is_ours(".sharecraft-tmp-0a1b"));
    assert!(is_ours(".sharecraft-write-check-0a1b.tmp"));
    assert!(!is_ours("sharecraft-tmp-0a1b"));
    assert!(!is_ours("report.docx"));
}

/// Writes `bytes` over docs/a.txt (or as docs/new.txt when `base` is `None`) for `entry`.
async fn write_a(
    c: &ShareConn,
    path: &str,
    file: &Held,
    base: Option<&ShareBase>,
    entry: Uuid,
) -> Result<server::share::write::Written, ShareFault> {
    write_content(
        c,
        path,
        &file.path,
        &file.sha,
        file.size,
        base,
        entry,
        today(),
    )
    .await
}

fn covered_paths(share: &FakeShare) -> Vec<String> {
    share
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(".sharecraft-bin/covered/") && p.ends_with(".txt"))
        .collect()
}

#[tokio::test]
async fn a_try_stopped_between_the_two_renames_is_made_whole() {
    let share = share();
    share.no_replace_file();
    let c = conn(&share);
    let file = held(b"new a");
    let entry = Uuid::new_v4();
    share.go_offline_after_renames(1);

    let fault = write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap_err();
    assert_eq!(fault, ShareFault::Offline);
    // As a crash leaves it: the share's file in the holding folder, its name free.
    assert!(!share.exists("docs/a.txt"));
    assert_eq!(covered_paths(&share).len(), 1);

    share.offline(false);
    let written = write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap();

    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
    assert_eq!(written.covered, None, "the share's file was the one known");
    assert!(covered_paths(&share).is_empty(), "{:?}", share.paths());
}

#[tokio::test]
async fn a_stopped_try_over_a_changed_file_keeps_the_share_version() {
    let share = share();
    share.put_at("docs/a.txt", b"someone's edit", 77);
    share.no_replace_file();
    let c = conn(&share);
    let file = held(b"new a");
    let entry = Uuid::new_v4();
    share.go_offline_after_renames(1);
    write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap_err();

    share.offline(false);
    let written = write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap();

    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
    let covered = written.covered.expect("the share's version is kept");
    assert_eq!(share.bytes(&covered).unwrap(), b"someone's edit");
    assert_eq!(covered_paths(&share), vec![covered]);
}

#[tokio::test]
async fn a_try_stopped_after_both_renames_is_adopted() {
    let share = share();
    share.put_at("docs/a.txt", b"someone's edit", 77);
    share.no_replace_file();
    let c = conn(&share);
    let file = held(b"new a");
    let entry = Uuid::new_v4();
    share.go_offline_after_renames(2);
    write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap_err();
    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");

    share.offline(false);
    share.clear_calls();
    let written = write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap();

    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
    let covered = written
        .covered
        .expect("the earlier try's cover is answered");
    assert_eq!(share.bytes(&covered).unwrap(), b"someone's edit");
    assert!(
        share
            .calls()
            .iter()
            .all(|call| !matches!(call, FakeCall::Rename(..) | FakeCall::Replace { .. })),
        "nothing is put in place twice: {:?}",
        share.calls()
    );
}

#[tokio::test]
async fn a_later_try_never_writes_over_an_earlier_cover() {
    let share = share();
    share.put_at("docs/a.txt", b"first edit", 77);
    share.no_replace_file();
    let c = conn(&share);
    let file = held(b"new a");
    let entry = Uuid::new_v4();
    share.go_offline_after_renames(2);
    write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap_err();
    // Someone writes over ShareCraft's bytes before the next try.
    share.offline(false);
    share.put_at("docs/a.txt", b"second edit", 78);

    let written = write_a(&c, "docs/a.txt", &file, Some(&base_of_a()), entry)
        .await
        .unwrap();

    assert_eq!(share.bytes("docs/a.txt").unwrap(), b"new a");
    let covered = written.covered.expect("the second edit is kept");
    assert_eq!(share.bytes(&covered).unwrap(), b"second edit");
    let kept: Vec<Vec<u8>> = covered_paths(&share)
        .iter()
        .map(|p| share.bytes(p).unwrap())
        .collect();
    assert!(
        kept.contains(&b"first edit".to_vec()),
        "{:?}",
        share.paths()
    );
}

#[tokio::test]
async fn a_reservation_left_by_a_stopped_try_is_its_own() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new file");
    let entry = Uuid::new_v4();
    // The temporary file, the reservation, then the share is gone.
    share.go_offline_after(2);
    write_a(&c, "docs/new.txt", &file, None, entry)
        .await
        .unwrap_err();
    assert!(share.exists("docs/new.txt"), "the reservation is left");

    share.offline(false);
    let written = write_a(&c, "docs/new.txt", &file, None, entry)
        .await
        .unwrap();

    assert_eq!(share.bytes("docs/new.txt").unwrap(), b"new file");
    assert_eq!(written.covered, None);
    assert!(!share.exists("docs/new (2).txt"));
    assert!(covered_paths(&share).is_empty(), "{:?}", share.paths());
}

#[tokio::test]
async fn another_entry_never_takes_a_reservation() {
    let share = share();
    let c = conn(&share);
    let file = held(b"new file");
    share.go_offline_after(2);
    write_a(&c, "docs/new.txt", &file, None, Uuid::new_v4())
        .await
        .unwrap_err();
    share.offline(false);

    let fault = write_a(&c, "docs/new.txt", &file, None, Uuid::new_v4())
        .await
        .unwrap_err();

    assert_eq!(fault, ShareFault::NameTaken);
}

#[tokio::test]
async fn without_replace_file_a_refused_rename_removes_the_reservation() {
    let share = share();
    share.no_replace_file();
    share.refuse_rename_to_once("docs/new.txt");
    let c = conn(&share);
    let file = held(b"new file");

    write_a(&c, "docs/new.txt", &file, None, Uuid::new_v4())
        .await
        .unwrap_err();

    assert!(!share.exists("docs/new.txt"), "{:?}", share.paths());
    assert!(covered_paths(&share).is_empty(), "{:?}", share.paths());
}
