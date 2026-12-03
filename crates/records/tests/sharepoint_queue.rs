#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::collections::HashSet;

use collab_core::ids::{NodeId, UserId};
use common::{delete, document_in, new_id, put, site, user};
use records::test_support::TestDb;
use records::{
    AccessError, AwayReason, EntryState, NewGraphLibrary, NewGraphState, NewGraphTenant, NewOp,
    NewPendingWrite, NewSource, NewVersion, NodeKind, OpKind, PendingState, Queued, S3Place,
    SealedRow, SecretId, SourceItem, SourceKind, SourceMode, Tri, VersionReason, Versioning,
    WriteState, graph_tag_parts, s3_location,
};
use revisions::BlobRef;
use serde_json::json;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const TENANT_GUID: &str = "11111111-2222-3333-4444-555555555555";
const CLIENT_GUID: &str = "66666666-7777-8888-9999-000000000000";

struct Fixture {
    test: TestDb,
    user: UserId,
    site: NodeId,
    /// A SharePoint library, read and write.
    library: NodeId,
}

fn t0() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH + Duration::days(20_000)
}

async fn secret(test: &TestDb, bytes: &[u8]) -> SecretId {
    test.db
        .put_secret(&SealedRow {
            key_id: 1,
            nonce: [7; 12],
            ciphertext: bytes.to_vec(),
        })
        .await
        .unwrap()
}

fn sharepoint_source(library: NodeId, by: UserId) -> NewSource {
    NewSource {
        library,
        kind: SourceKind::SharePoint,
        owner: String::new(),
        repo: String::new(),
        branch: String::new(),
        folder: String::new(),
        location: None,
        mode: SourceMode::ReadOnly,
        token: None,
        poll_seconds: 300,
        connected_by: by,
    }
}

/// An empty library of `f`'s site, connected to SharePoint and read-only.
async fn sharepoint_library(f: &Fixture, name: &str, drive: &str) -> NodeId {
    let library = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        name,
    )
    .await;
    let tenant = Uuid::new_v4();
    let sealed = secret(&f.test, drive.as_bytes()).await;
    f.test
        .db
        .put_graph_tenant(&NewGraphTenant {
            id: tenant,
            name: "Contoso".into(),
            host: format!("{drive}.sharepoint.com"),
            tenant_id: TENANT_GUID.into(),
            client_id: CLIENT_GUID.into(),
            secret: sealed,
            secret_expires: None,
            set_by: f.user,
            setup: None,
            check_pending: false,
        })
        .await
        .unwrap();
    let approval = f
        .test
        .db
        .approve_graph_library(&NewGraphLibrary {
            tenant,
            site_id: "contoso.sharepoint.com,aaaa,bbbb".into(),
            drive_id: drive.into(),
            name: format!("Documents {drive}"),
            web_url: "https://contoso.sharepoint.com/sites/team/Shared%20Documents".into(),
            approved_by: f.user,
        })
        .await
        .unwrap();
    f.test
        .db
        .connect_graph_source(
            &sharepoint_source(library, f.user),
            &NewGraphState {
                approval,
                folder_id: None,
                show_restricted: false,
            },
        )
        .await
        .unwrap();
    library
}

async fn fixture() -> Fixture {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let site = site(&test, "Site", Some(ann.id)).await;
    let mut f = Fixture {
        test,
        user: ann.id,
        site,
        library: site,
    };
    f.library = sharepoint_library(&f, "Team", "drive-1").await;
    assert!(
        f.test
            .db
            .set_source_mode(f.library, SourceMode::ReadWrite)
            .await
            .unwrap()
    );
    f
}

/// A library connected to a bucket, read and write.
async fn s3_library(f: &Fixture) -> NodeId {
    f.test
        .db
        .set_setting(
            f.user,
            records::S3_ENDPOINTS,
            json!([{
                "name": "r2",
                "url": "https://r2.example.com",
                "region": "auto",
                "path_style": true,
                "allow": [],
            }]),
        )
        .await
        .unwrap();
    let library = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Bucket",
    )
    .await;
    let token = secret(&f.test, b"sealed key").await;
    f.test
        .db
        .connect_s3_source(
            &NewSource {
                library,
                kind: SourceKind::S3,
                owner: String::new(),
                repo: String::new(),
                branch: String::new(),
                folder: String::new(),
                location: Some(s3_location("r2", "bucket", "")),
                mode: SourceMode::ReadOnly,
                token: Some(token),
                poll_seconds: 300,
                connected_by: f.user,
            },
            &S3Place {
                endpoint: "r2".into(),
                bucket: "bucket".into(),
                prefix: String::new(),
                access_key_id: "AKIAEXAMPLE".into(),
                versioning: Versioning::Unknown,
                conditional: Tri::Unknown,
            },
        )
        .await
        .unwrap();
    assert!(
        f.test
            .db
            .set_source_mode(library, SourceMode::ReadWrite)
            .await
            .unwrap()
    );
    library
}

fn tag(size: u64, hash: &str) -> String {
    let tag = format!("q{size}-{hash}");
    assert!(graph_tag_parts(&tag, size).is_some());
    tag
}

/// A document node of `library` the sync has recorded, with `remote_id`.
async fn tracked(f: &Fixture, library: NodeId, name: &str, size: u64, hash: &str) -> NodeId {
    let node: NodeId = document_in(&f.test, f.user, library, f.site, name)
        .await
        .into();
    f.test
        .db
        .upsert_source_items(
            library,
            &[SourceItem {
                node,
                path: name.into(),
                repository_path: name.into(),
                blob_sha: Some(tag(size, hash)),
                size: i64::try_from(size).unwrap(),
                remote_id: Some(format!("item-{name}")),
            }],
        )
        .await
        .unwrap();
    // As a read of the item does, so that it has a revision and a modification time.
    let tag = tag(size, hash);
    assert!(
        f.test
            .db
            .set_graph_seen(node, &tag, &tag, size, 1_700_000_000_000_000_000)
            .await
            .unwrap()
    );
    node
}

/// Pins `bytes` as the caller of a stage does, then stages them for `node`.
async fn stage(
    f: &Fixture,
    library: NodeId,
    node: NodeId,
    bytes: &[u8],
    flush: bool,
    now: OffsetDateTime,
) -> BlobRef {
    let blob = BlobRef::of(bytes);
    f.test.db.pin_cached(&blob, now).await.unwrap();
    f.test
        .db
        .stage_write(&NewPendingWrite {
            node,
            library,
            path: "file.txt",
            blob,
            base_tag: None,
            seen_revision: None,
            by: f.user,
            flush,
            room: false,
            now,
        })
        .await
        .unwrap();
    blob
}

/// The op that makes the folder `node` in the fixture's library.
fn folder_op<'a>(f: &Fixture, node: NodeId, name: &'a str) -> NewOp<'a> {
    NewOp {
        library: f.library,
        node,
        kind: OpKind::Folder,
        name: Some(name),
        parent: Some(f.library),
        old_name: None,
        old_parent: None,
        base_tag: None,
        by: f.user,
        now: t0(),
    }
}

fn is_revision(text: &str) -> bool {
    text.len() == 40
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn new_version<'a>(f: &Fixture, node: NodeId, size: u64) -> NewVersion<'a> {
    NewVersion {
        library: f.library,
        node,
        graph_version: None,
        label: None,
        size,
        modified_ns: Some(1_700_000_000_000_000_000),
        modified_by: Some("Ann"),
        by_user: Some(f.user),
        blob: None,
        reason: VersionReason::Listed,
        covered: false,
        now: t0(),
    }
}

#[tokio::test]
async fn sharepoint_can_be_read_write_and_s3_rules_stand() {
    let f = fixture().await;
    // The fixture switched it already; the table takes it, and a second switch changes nothing.
    assert!(
        !f.test
            .db
            .set_source_mode(f.library, SourceMode::ReadWrite)
            .await
            .unwrap()
    );
    let other = sharepoint_library(&f, "Other", "drive-2").await;
    assert!(
        f.test
            .db
            .set_source_mode(other, SourceMode::ReadWrite)
            .await
            .unwrap()
    );
    assert!(
        f.test
            .db
            .set_source_mode(other, SourceMode::ReadOnly)
            .await
            .unwrap()
    );
    // A connection is still made read-only.
    let third = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Third",
    )
    .await;
    let mut source = sharepoint_source(third, f.user);
    source.mode = SourceMode::ReadWrite;
    let tenant = Uuid::new_v4();
    let sealed = secret(&f.test, b"third").await;
    f.test
        .db
        .put_graph_tenant(&NewGraphTenant {
            id: tenant,
            name: "Fabrikam".into(),
            host: "fabrikam.sharepoint.com".into(),
            tenant_id: TENANT_GUID.into(),
            client_id: CLIENT_GUID.into(),
            secret: sealed,
            secret_expires: None,
            set_by: f.user,
            setup: None,
            check_pending: false,
        })
        .await
        .unwrap();
    let approval = f
        .test
        .db
        .approve_graph_library(&NewGraphLibrary {
            tenant,
            site_id: "fabrikam.sharepoint.com,aaaa,bbbb".into(),
            drive_id: "drive-3".into(),
            name: "Documents".into(),
            web_url: "https://fabrikam.sharepoint.com/sites/team/Shared%20Documents".into(),
            approved_by: f.user,
        })
        .await
        .unwrap();
    assert_eq!(
        f.test
            .db
            .connect_graph_source(
                &source,
                &NewGraphState {
                    approval,
                    folder_id: None,
                    show_restricted: false,
                },
            )
            .await,
        Err(AccessError::InvalidSetting)
    );

    // GitHub is never read and write.
    let github = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Code",
    )
    .await;
    f.test
        .db
        .connect_source(&NewSource {
            library: github,
            kind: SourceKind::Github,
            owner: "thinecraft".into(),
            repo: "docs".into(),
            branch: "main".into(),
            folder: String::new(),
            location: None,
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 300,
            connected_by: f.user,
        })
        .await
        .unwrap();
    // Since migration 0037 a GitHub library may be read and write in the records (the server
    // keeps it read-only until GitHub write-back is built).
    assert_eq!(
        f.test
            .db
            .set_source_mode(github, SourceMode::ReadWrite)
            .await,
        Ok(true)
    );

    // S3 stays as it was: read and write, blocked and unblocked, never away through the queue.
    let bucket = s3_library(&f).await;
    assert!(
        f.test
            .db
            .set_write_state(bucket, WriteState::Blocked, Some("denied"))
            .await
            .unwrap()
    );
    assert_eq!(
        f.test.db.write_state(bucket).await.unwrap(),
        Some((WriteState::Blocked, Some("denied".into())))
    );
    assert_eq!(
        f.test
            .db
            .queue_op(&NewOp {
                library: bucket,
                ..folder_op(&f, new_id(), "x")
            })
            .await,
        Err(AccessError::LibraryReadOnly)
    );
    // A read-only SharePoint library takes no queued change either.
    assert!(
        !f.test
            .db
            .set_source_mode(other, SourceMode::ReadOnly)
            .await
            .unwrap(),
        "already read-only"
    );
    assert_eq!(
        f.test
            .db
            .queue_op(&NewOp {
                library: other,
                ..folder_op(&f, new_id(), "x")
            })
            .await,
        Err(AccessError::LibraryReadOnly)
    );
    assert_eq!(
        f.test.db.read_write_sharepoint_libraries().await.unwrap(),
        vec![f.library]
    );
}

#[tokio::test]
async fn content_and_ops_share_one_order() {
    let f = fixture().await;
    let a: NodeId = document_in(&f.test, f.user, f.library, f.site, "A.txt")
        .await
        .into();
    let folder = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(f.library),
        f.site,
        "B",
    )
    .await;

    stage(&f, f.library, a, b"one", false, t0()).await;
    let first = f.test.db.pending_write(a).await.unwrap().unwrap();
    let op = f
        .test
        .db
        .queue_op(&folder_op(&f, folder, "B"))
        .await
        .unwrap();
    assert!(first.seq.unwrap() < op);

    stage(&f, f.library, a, b"two", false, t0() + Duration::seconds(1)).await;
    let second = f.test.db.pending_write(a).await.unwrap().unwrap();
    assert!(
        second.seq.unwrap() > op,
        "a save restamps: the latest bytes go after every change made before them"
    );

    let queue = f.test.db.sharepoint_queue(f.library).await.unwrap();
    let seqs: Vec<i64> = queue.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![op, second.seq.unwrap()], "B, then A");
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
    match &queue[0].what {
        Queued::Op {
            kind,
            name,
            parent,
            old_name,
            old_parent,
            base_tag,
            state,
            error,
            attempts,
            next_try_at,
        } => {
            assert_eq!(*kind, OpKind::Folder);
            assert_eq!(name.as_deref(), Some("B"));
            assert_eq!(*parent, Some(f.library));
            assert_eq!((old_name, old_parent, base_tag), (&None, &None, &None));
            assert_eq!(*state, EntryState::Ready);
            assert_eq!((error, *attempts, next_try_at), (&None, 0, &None));
        }
        other => panic!("expected an op, got {other:?}"),
    }
    assert_eq!(queue[0].node, folder);
    assert_eq!(queue[0].library, f.library);
    assert_eq!(queue[0].by, f.user);
    assert_eq!(queue[0].made_at, t0());
    match &queue[1].what {
        Queued::Content(write) => {
            assert_eq!(write.node, a);
            assert_eq!(write.blob, BlobRef::of(b"two"));
        }
        other => panic!("expected content, got {other:?}"),
    }
    assert_eq!(queue[1].node, a);
}

#[tokio::test]
async fn s3_rows_have_no_seq_and_stay_due() {
    let f = fixture().await;
    let bucket = s3_library(&f).await;
    let node: NodeId = document_in(&f.test, f.user, bucket, f.site, "A.txt")
        .await
        .into();
    stage(&f, bucket, node, b"bytes", true, t0()).await;
    let row = f.test.db.pending_write(node).await.unwrap().unwrap();
    assert_eq!(row.seq, None);
    assert_eq!(row.waiting, None);
    let due = f.test.db.due_writes(t0(), 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].node, node);
    assert!(f.test.db.sharepoint_queue(bucket).await.unwrap().is_empty());
}

#[tokio::test]
async fn sharepoint_rows_are_not_in_due_writes() {
    let f = fixture().await;
    let node: NodeId = document_in(&f.test, f.user, f.library, f.site, "A.txt")
        .await
        .into();
    stage(&f, f.library, node, b"bytes", true, t0()).await;
    let row = f.test.db.pending_write(node).await.unwrap().unwrap();
    assert!(row.seq.is_some());
    assert!(row.flush);
    assert!(
        f.test
            .db
            .due_writes(t0() + Duration::days(1), 10)
            .await
            .unwrap()
            .is_empty(),
        "the S3 worker reads only rows without a seq"
    );
}

#[tokio::test]
async fn read_only_refused_while_ops_wait() {
    let f = fixture().await;
    let folder = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(f.library),
        f.site,
        "B",
    )
    .await;
    let seq = f
        .test
        .db
        .queue_op(&folder_op(&f, folder, "B"))
        .await
        .unwrap();
    assert_eq!(
        f.test
            .db
            .set_source_mode(f.library, SourceMode::ReadOnly)
            .await,
        Err(AccessError::WritesPending)
    );
    assert_eq!(
        f.test.db.disconnect_source(f.library).await,
        Err(AccessError::WritesPending)
    );
    assert!(f.test.db.finish_op(seq).await.unwrap());
    assert!(!f.test.db.finish_op(seq).await.unwrap());
    assert!(
        f.test
            .db
            .set_source_mode(f.library, SourceMode::ReadOnly)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn away_round_trip() {
    let f = fixture().await;
    assert_eq!(f.test.db.away(f.library).await.unwrap(), None);
    assert!(
        f.test
            .db
            .set_away(f.library, AwayReason::Unreachable, t0())
            .await
            .unwrap()
    );
    assert!(
        !f.test
            .db
            .set_away(
                f.library,
                AwayReason::Throttled,
                t0() + Duration::minutes(5)
            )
            .await
            .unwrap(),
        "already away: not newly"
    );
    let away = f.test.db.away(f.library).await.unwrap().unwrap();
    assert_eq!(away.since, t0(), "away since the first time");
    assert_eq!(away.reason, AwayReason::Throttled, "for the latest reason");
    assert_eq!(away.checked_at, None);
    assert_eq!(
        f.test.db.write_state(f.library).await.unwrap().unwrap().0,
        WriteState::Away
    );

    let checked = t0() + Duration::minutes(10);
    f.test
        .db
        .note_away_checked(f.library, checked)
        .await
        .unwrap();
    assert_eq!(
        f.test.db.away(f.library).await.unwrap().unwrap().checked_at,
        Some(checked)
    );

    assert!(f.test.db.clear_away(f.library).await.unwrap());
    assert!(!f.test.db.clear_away(f.library).await.unwrap());
    assert_eq!(f.test.db.away(f.library).await.unwrap(), None);
    assert_eq!(
        f.test.db.write_state(f.library).await.unwrap().unwrap().0,
        WriteState::Ok
    );
    // Going away again starts a new spell.
    assert!(
        f.test
            .db
            .set_away(f.library, AwayReason::CheckOut, t0() + Duration::hours(1))
            .await
            .unwrap()
    );
    let again = f.test.db.away(f.library).await.unwrap().unwrap();
    assert_eq!(again.since, t0() + Duration::hours(1));
    assert_eq!(again.checked_at, None);
    // Setting the state to anything else ends it.
    f.test
        .db
        .set_write_state(f.library, WriteState::Ok, None)
        .await
        .unwrap();
    assert_eq!(f.test.db.away(f.library).await.unwrap(), None);
}

#[tokio::test]
async fn kept_bytes_are_never_cold_and_not_counted() {
    let f = fixture().await;
    let node = tracked(&f, f.library, "A.txt", 10, "AAA").await;
    let kept = BlobRef::of(b"0123456789");
    let loose = BlobRef::of(b"twenty bytes of text");
    f.test.db.pin_cached(&kept, t0()).await.unwrap();
    f.test
        .db
        .pin_cached(&loose, t0() + Duration::seconds(5))
        .await
        .unwrap();
    f.test
        .db
        .record_version(&NewVersion {
            blob: Some(kept),
            reason: VersionReason::Sent,
            ..new_version(&f, node, 10)
        })
        .await
        .unwrap();

    let cold = f.test.db.coldest_cached(100).await.unwrap();
    assert_eq!(cold, vec![loose], "the kept bytes are never cold");
    assert!(!f.test.db.unpin_cached(&kept.sha256).await.unwrap());
    assert_eq!(
        f.test.db.cached_bytes().await.unwrap(),
        20,
        "kept bytes are not counted"
    );

    // A switch to read-only releases everything to ordinary cache at once.
    assert!(
        f.test
            .db
            .set_source_mode(f.library, SourceMode::ReadOnly)
            .await
            .unwrap()
    );
    let cold = f.test.db.coldest_cached(100).await.unwrap();
    assert_eq!(cold, vec![kept, loose]);
    assert_eq!(f.test.db.cached_bytes().await.unwrap(), 30);
    assert!(f.test.db.unpin_cached(&kept.sha256).await.unwrap());
}

#[tokio::test]
async fn replaced_bytes_become_a_version() {
    let f = fixture().await;
    let node = tracked(&f, f.library, "A.txt", 4, "AAA").await;
    let first = tag(4, "AAA");
    let second = tag(6, "BBB");
    let third = tag(8, "CCC");
    let mtime_two = 1_700_000_001_000_000_000_i64;
    // Seen once more, so the item has a modification time of its own.
    assert!(
        f.test
            .db
            .set_graph_seen(node, &first, &first, 4, 1_700_000_000_000_000_000)
            .await
            .unwrap()
    );
    let old = BlobRef::of(b"four");
    f.test.db.pin_cached(&old, t0()).await.unwrap();
    assert!(
        f.test
            .db
            .set_external_content(node, &first, &old.sha256, t0())
            .await
            .unwrap()
            .is_some()
    );
    assert!(f.test.db.versions_of(node).await.unwrap().is_empty());

    // SharePoint changed the file: the bytes held are recorded before they are forgotten.
    assert!(
        f.test
            .db
            .set_graph_seen(node, &first, &second, 6, mtime_two)
            .await
            .unwrap()
    );
    let versions = f.test.db.versions_of(node).await.unwrap();
    assert_eq!(versions.len(), 1);
    let v = &versions[0];
    assert_eq!(v.reason, VersionReason::Replaced);
    assert_eq!(v.size, 4);
    assert_eq!(v.modified_ns, Some(1_700_000_000_000_000_000));
    assert_eq!(v.sha256, Some(old.sha256));
    assert_eq!(v.library, f.library);
    assert!(is_revision(&v.revision));
    assert!(!v.covered);
    assert_eq!(f.test.db.coldest_cached(10).await.unwrap(), vec![]);
    assert_eq!(
        f.test
            .db
            .version_by_revision(node, &v.revision)
            .await
            .unwrap()
            .as_ref(),
        Some(v)
    );

    // The sync's own write of a changed item does the same.
    let newer = BlobRef::of(b"six!!!");
    f.test.db.pin_cached(&newer, t0()).await.unwrap();
    f.test
        .db
        .set_external_content(node, &second, &newer.sha256, t0())
        .await
        .unwrap()
        .unwrap();
    f.test
        .db
        .upsert_source_items(
            f.library,
            &[SourceItem {
                node,
                path: "A.txt".into(),
                repository_path: "A.txt".into(),
                blob_sha: Some(third.clone()),
                size: 8,
                remote_id: Some("item-A.txt".into()),
            }],
        )
        .await
        .unwrap();
    let versions = f.test.db.versions_of(node).await.unwrap();
    assert_eq!(versions.len(), 2);
    assert!(versions.iter().any(|v| v.sha256 == Some(newer.sha256)
        && v.size == 6
        && v.modified_ns == Some(mtime_two)));
    // The same tag again records nothing.
    f.test
        .db
        .upsert_source_items(
            f.library,
            &[SourceItem {
                node,
                path: "A.txt".into(),
                repository_path: "A.txt".into(),
                blob_sha: Some(third.clone()),
                size: 8,
                remote_id: Some("item-A.txt".into()),
            }],
        )
        .await
        .unwrap();
    assert_eq!(f.test.db.versions_of(node).await.unwrap().len(), 2);

    // A read-only library keeps nothing of what it replaces.
    let ro = sharepoint_library(&f, "Reader", "drive-2").await;
    let other = tracked(&f, ro, "R.txt", 4, "AAA").await;
    let r_first = tag(4, "AAA");
    let held = BlobRef::of(b"read");
    f.test.db.pin_cached(&held, t0()).await.unwrap();
    f.test
        .db
        .set_external_content(other, &r_first, &held.sha256, t0())
        .await
        .unwrap()
        .unwrap();
    assert!(
        f.test
            .db
            .set_graph_seen(
                other,
                &r_first,
                &tag(5, "DDD"),
                5,
                1_700_000_002_000_000_000
            )
            .await
            .unwrap()
    );
    assert!(f.test.db.versions_of(other).await.unwrap().is_empty());
}

#[tokio::test]
async fn version_revision_is_40_hex_and_unique() {
    let f = fixture().await;
    let node = tracked(&f, f.library, "A.txt", 4, "AAA").await;
    let mut revisions = HashSet::new();
    for n in 0..5 {
        let revision = f
            .test
            .db
            .record_version(&NewVersion {
                reason: VersionReason::Sent,
                ..new_version(&f, node, n)
            })
            .await
            .unwrap();
        assert!(is_revision(&revision), "{revision}");
        assert!(revisions.insert(revision), "revisions are unique");
    }
    // Listed with a SharePoint version id: recorded again, it is the same row.
    let listed = NewVersion {
        graph_version: Some("2.0"),
        label: Some("2.0"),
        ..new_version(&f, node, 7)
    };
    let one = f.test.db.record_version(&listed).await.unwrap();
    let two = f.test.db.record_version(&listed).await.unwrap();
    assert_eq!(one, two);
    assert_eq!(f.test.db.versions_of(node).await.unwrap().len(), 6);

    let row = f
        .test
        .db
        .version_by_revision(node, &one)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.graph_version.as_deref(), Some("2.0"));
    assert_eq!(row.label.as_deref(), Some("2.0"));
    assert_eq!(row.size, 7);
    assert_eq!(row.modified_by.as_deref(), Some("Ann"));
    assert_eq!(row.by_user, Some(f.user));
    assert_eq!(row.sha256, None);
    assert_eq!(row.reason, VersionReason::Listed);
    assert_eq!(row.recorded_at, t0());
    let elsewhere = tracked(&f, f.library, "B.txt", 4, "BBB").await;
    assert_eq!(
        f.test
            .db
            .version_by_revision(elsewhere, &one)
            .await
            .unwrap(),
        None
    );

    // Holding the bytes of a version later pins them and keeps them.
    let bytes = BlobRef::of(b"held later");
    f.test.db.pin_cached(&bytes, t0()).await.unwrap();
    f.test.db.hold_version(row.id, &bytes, t0()).await.unwrap();
    let held = f
        .test
        .db
        .version_by_revision(node, &one)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.sha256, Some(bytes.sha256));
    assert!(f.test.db.coldest_cached(10).await.unwrap().is_empty());
    assert_eq!(f.test.db.drop_versions(&[node]).await.unwrap(), 6);
    assert!(f.test.db.versions_of(node).await.unwrap().is_empty());
}

#[tokio::test]
async fn listed_versions_are_replaced_by_the_new_list() {
    let f = fixture().await;
    let node = tracked(&f, f.library, "A.txt", 4, "AAA").await;
    let first = |id: &'static str, size| NewVersion {
        graph_version: Some(id),
        ..new_version(&f, node, size)
    };
    f.test
        .db
        .replace_listed_versions(node, &[first("1.0", 1), first("2.0", 2)])
        .await
        .unwrap();
    let kept = f
        .test
        .db
        .record_version(&NewVersion {
            reason: VersionReason::Sent,
            ..new_version(&f, node, 9)
        })
        .await
        .unwrap();
    f.test
        .db
        .replace_listed_versions(node, &[first("2.0", 2), first("3.0", 3)])
        .await
        .unwrap();
    let versions = f.test.db.versions_of(node).await.unwrap();
    let mut ids: Vec<_> = versions
        .iter()
        .filter_map(|v| v.graph_version.clone())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["2.0", "3.0"], "1.0 left SharePoint's list");
    assert!(versions.iter().any(|v| v.revision == kept), "ours stays");
}

#[tokio::test]
async fn holding_counts_files_bytes_and_versions() {
    let f = fixture().await;
    let a = tracked(&f, f.library, "A.txt", 4, "AAA").await;
    let b = tracked(&f, f.library, "B.txt", 6, "BBB").await;
    let c = tracked(&f, f.library, "C.txt", 10, "CCC").await;
    // A folder, and a file in the bin, are not files held.
    let folder = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(f.library),
        f.site,
        "F",
    )
    .await;
    f.test
        .db
        .upsert_source_items(
            f.library,
            &[SourceItem {
                node: folder,
                path: "F".into(),
                repository_path: "F".into(),
                blob_sha: None,
                size: 0,
                remote_id: Some("item-F".into()),
            }],
        )
        .await
        .unwrap();
    let binned = tracked(&f, f.library, "D.txt", 100, "DDD").await;
    delete(&f.test, binned).await;

    let h = f.test.db.holding(f.library).await.unwrap();
    assert_eq!(
        (
            h.files,
            h.files_held,
            h.bytes,
            h.bytes_held,
            h.version_bytes
        ),
        (3, 0, 20, 0, 0)
    );
    assert_eq!(
        f.test.db.unheld_files(f.library, 10).await.unwrap().len(),
        3
    );

    for (node, size, hash, bytes) in [(a, 4, "AAA", &b"four"[..]), (b, 6, "BBB", &b"six!!!"[..])] {
        let blob = BlobRef::of(bytes);
        f.test.db.pin_cached(&blob, t0()).await.unwrap();
        f.test
            .db
            .set_external_content(node, &tag(size, hash), &blob.sha256, t0())
            .await
            .unwrap()
            .unwrap();
    }
    let seven = BlobRef::of(b"7 bytes");
    f.test.db.pin_cached(&seven, t0()).await.unwrap();
    f.test
        .db
        .record_version(&NewVersion {
            blob: Some(seven),
            reason: VersionReason::Opened,
            ..new_version(&f, c, 7)
        })
        .await
        .unwrap();
    // A version without bytes here adds nothing.
    f.test
        .db
        .record_version(&NewVersion {
            graph_version: Some("1.0"),
            ..new_version(&f, c, 50)
        })
        .await
        .unwrap();

    let h = f.test.db.holding(f.library).await.unwrap();
    assert_eq!(
        (
            h.files,
            h.files_held,
            h.bytes,
            h.bytes_held,
            h.version_bytes
        ),
        (3, 2, 20, 10, 7)
    );
    assert_eq!(
        f.test.db.unheld_files(f.library, 10).await.unwrap(),
        vec![c]
    );
    assert_eq!(f.test.db.unheld_files(f.library, 0).await.unwrap(), vec![]);
}

#[tokio::test]
async fn queued_nodes_include_new_folders_and_deleted_ids() {
    let f = fixture().await;
    let new_folder = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(f.library),
        f.site,
        "New",
    )
    .await;
    let inside: NodeId = document_in(&f.test, f.user, new_folder, f.site, "In.txt")
        .await
        .into();
    let doomed = tracked(&f, f.library, "Gone.txt", 4, "AAA").await;
    let moved = tracked(&f, f.library, "Moved.txt", 4, "BBB").await;

    let create = f
        .test
        .db
        .queue_op(&folder_op(&f, new_folder, "New"))
        .await
        .unwrap();
    stage(&f, f.library, inside, b"in", false, t0()).await;
    f.test
        .db
        .queue_op(&NewOp {
            node: doomed,
            kind: OpKind::Delete,
            name: None,
            parent: None,
            base_tag: Some("q4-AAA"),
            ..folder_op(&f, doomed, "x")
        })
        .await
        .unwrap();
    f.test
        .db
        .queue_op(&NewOp {
            node: moved,
            kind: OpKind::Rename,
            name: Some("Renamed.txt"),
            parent: Some(new_folder),
            old_name: Some("Moved.txt"),
            old_parent: Some(f.library),
            ..folder_op(&f, moved, "x")
        })
        .await
        .unwrap();

    let queued = f.test.db.sharepoint_queued_nodes(f.library).await.unwrap();
    assert_eq!(
        queued.nodes,
        HashSet::from([new_folder, inside, doomed, moved])
    );
    assert_eq!(queued.new_folders, HashSet::from([new_folder]));
    assert_eq!(
        queued.deleted_remote_ids,
        HashSet::from(["item-Gone.txt".to_owned()])
    );

    // Once the create is sent the folder is no longer new.
    assert!(f.test.db.finish_op(create).await.unwrap());
    f.test
        .db
        .set_remote_id(new_folder, "item-New")
        .await
        .unwrap();
    let queued = f.test.db.sharepoint_queued_nodes(f.library).await.unwrap();
    assert!(queued.new_folders.is_empty());
    assert!(queued.nodes.contains(&inside));
    assert!(!queued.nodes.contains(&new_folder));
}

#[tokio::test]
async fn entries_wait_fail_retry_and_drop() {
    let f = fixture().await;
    let node: NodeId = document_in(&f.test, f.user, f.library, f.site, "A.txt")
        .await
        .into();
    let folder = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(f.library),
        f.site,
        "B",
    )
    .await;
    stage(&f, f.library, node, b"bytes", false, t0()).await;
    let content = f.test.db.pending_write(node).await.unwrap().unwrap();
    let content_seq = content.seq.unwrap();
    let op_seq = f
        .test
        .db
        .queue_op(&folder_op(&f, folder, "B"))
        .await
        .unwrap();
    assert_eq!(f.test.db.queue_counts(f.library).await.unwrap(), (2, 0));

    let later = t0() + Duration::minutes(5);
    f.test
        .db
        .wait_entry(content_seq, "Checked out in SharePoint.", later)
        .await
        .unwrap();
    f.test
        .db
        .wait_entry(op_seq, "SharePoint is busy.", later)
        .await
        .unwrap();
    let waiting = f.test.db.pending_write(node).await.unwrap().unwrap();
    assert_eq!(waiting.state, PendingState::Waiting);
    assert_eq!(
        waiting.waiting.as_deref(),
        Some("Checked out in SharePoint.")
    );
    assert_eq!(waiting.next_try_at, Some(later));
    assert_eq!(waiting.attempts, 0, "waiting is not an attempt");
    let queue = f.test.db.sharepoint_queue(f.library).await.unwrap();
    match &queue[0].what {
        Queued::Content(w) => assert_eq!(w.state, PendingState::Waiting),
        other => panic!("{other:?}"),
    }
    match &queue[1].what {
        Queued::Op {
            state,
            error,
            next_try_at,
            attempts,
            ..
        } => {
            assert_eq!(*state, EntryState::Waiting);
            assert_eq!(error.as_deref(), Some("SharePoint is busy."));
            assert_eq!(*next_try_at, Some(later));
            assert_eq!(*attempts, 0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(f.test.db.queue_counts(f.library).await.unwrap(), (2, 0));

    f.test
        .db
        .fail_entry(op_seq, "That name is not allowed.")
        .await
        .unwrap();
    f.test
        .db
        .fail_entry(content_seq, "Too large.")
        .await
        .unwrap();
    assert_eq!(f.test.db.queue_counts(f.library).await.unwrap(), (0, 2));
    let failed = f.test.db.pending_write(node).await.unwrap().unwrap();
    assert_eq!(failed.state, PendingState::Failed);
    assert_eq!(failed.error.as_deref(), Some("Too large."));
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.waiting, None);

    // Retry makes both of a node's entries ready.
    assert!(
        f.test
            .db
            .retry_entries(f.library, node, later)
            .await
            .unwrap()
    );
    assert!(
        !f.test
            .db
            .retry_entries(f.library, new_id(), later)
            .await
            .unwrap()
    );
    let retried = f.test.db.pending_write(node).await.unwrap().unwrap();
    assert_ne!(retried.state, PendingState::Failed);
    assert_eq!(retried.next_try_at, Some(later));
    assert_eq!(retried.attempts, 0, "a person's Retry counts from 0 again");
    assert_eq!(f.test.db.queue_counts(f.library).await.unwrap(), (1, 1));
    assert!(
        f.test
            .db
            .retry_entries(f.library, folder, later)
            .await
            .unwrap()
    );
    assert_eq!(f.test.db.queue_counts(f.library).await.unwrap(), (2, 0));

    // Dropping removes entries of both kinds.
    assert_eq!(
        f.test
            .db
            .drop_entries(&[content_seq, op_seq, 9_999_999])
            .await
            .unwrap(),
        2
    );
    assert!(
        f.test
            .db
            .sharepoint_queue(f.library)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(f.test.db.pending_write(node).await.unwrap().is_none());
}

#[tokio::test]
async fn sharepoint_binned_follows_the_library() {
    let f = fixture().await;
    let bucket = s3_library(&f).await;
    let kept = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(f.library),
        f.site,
        "Old",
    )
    .await;
    let elsewhere = put(
        &f.test,
        new_id(),
        NodeKind::Folder,
        Some(bucket),
        f.site,
        "Old",
    )
    .await;
    assert!(
        !f.test.db.sharepoint_binned(kept).await.unwrap(),
        "not in the bin"
    );
    delete(&f.test, kept).await;
    delete(&f.test, elsewhere).await;
    assert!(f.test.db.sharepoint_binned(kept).await.unwrap());
    assert!(!f.test.db.sharepoint_binned(elsewhere).await.unwrap());
    assert!(!f.test.db.sharepoint_binned(new_id()).await.unwrap());
    f.test
        .db
        .set_source_mode(f.library, SourceMode::ReadOnly)
        .await
        .unwrap();
    assert!(!f.test.db.sharepoint_binned(kept).await.unwrap());
}
