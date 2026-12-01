#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::{NodeId, UserId};
use common::{document_in, new_id, put, site, user};
use records::test_support::TestDb;
use records::{
    AccessError, ExternalEntry, GraphItem, GraphKind, NewGraphLibrary, NewGraphState,
    NewGraphTenant, NewSource, NodeChange, NodeKind, NodeRow, SealedRow, SecretId, SourceItem,
    SourceKind, SourceMode, SourceState, Unavailable,
};
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

const TENANT_GUID: &str = "11111111-2222-3333-4444-555555555555";
const CLIENT_GUID: &str = "66666666-7777-8888-9999-000000000000";

struct Fixture {
    test: TestDb,
    user: UserId,
    site: NodeId,
    library: NodeId,
}

async fn fixture() -> Fixture {
    let test = TestDb::create().await;
    let ann = user(&test, "Ann", true).await;
    let site = site(&test, "Site", Some(ann.id)).await;
    let library = put(
        &test,
        new_id(),
        NodeKind::Library,
        Some(site),
        site,
        "Library",
    )
    .await;
    Fixture {
        test,
        user: ann.id,
        site,
        library,
    }
}

async fn secret(f: &Fixture, bytes: &[u8]) -> SecretId {
    f.test
        .db
        .put_secret(&SealedRow {
            key_id: 1,
            nonce: [7; 12],
            ciphertext: bytes.to_vec(),
        })
        .await
        .unwrap()
}

fn new_tenant(f: &Fixture, id: Uuid, host: &str, secret: SecretId) -> NewGraphTenant {
    NewGraphTenant {
        id,
        name: "Contoso".into(),
        host: host.into(),
        tenant_id: TENANT_GUID.into(),
        client_id: CLIENT_GUID.into(),
        secret,
        secret_expires: None,
        set_by: f.user,
        setup: None,
        check_pending: false,
    }
}

async fn tenant(f: &Fixture, host: &str) -> Uuid {
    let id = Uuid::new_v4();
    let secret = secret(f, host.as_bytes()).await;
    f.test
        .db
        .put_graph_tenant(&new_tenant(f, id, host, secret))
        .await
        .unwrap();
    id
}

fn new_library(f: &Fixture, tenant: Uuid, drive: &str) -> NewGraphLibrary {
    NewGraphLibrary {
        tenant,
        site_id: "contoso.sharepoint.com,aaaa,bbbb".into(),
        drive_id: drive.into(),
        name: format!("Documents {drive}"),
        web_url: "https://contoso.sharepoint.com/sites/team/Shared%20Documents".into(),
        approved_by: f.user,
    }
}

fn new_source(f: &Fixture, library: NodeId) -> NewSource {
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
        connected_by: f.user,
    }
}

fn state(approval: Uuid) -> NewGraphState {
    NewGraphState {
        approval,
        folder_id: None,
        show_restricted: false,
    }
}

/// A tenant, an approved library, and `f.library` connected to it.
async fn connected(f: &Fixture) -> Uuid {
    let tenant = tenant(f, "contoso.sharepoint.com").await;
    let approval = f
        .test
        .db
        .approve_graph_library(&new_library(f, tenant, "drive-1"))
        .await
        .unwrap();
    f.test
        .db
        .connect_graph_source(&new_source(f, f.library), &state(approval))
        .await
        .unwrap();
    approval
}

fn item(id: &str, name: &str) -> GraphItem {
    GraphItem {
        id: id.into(),
        parent_id: Some("root".into()),
        name: name.into(),
        kind: GraphKind::File,
        size: 10,
        etag: Some("\"{ETAG},1\"".into()),
        quick_xor: Some("AAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
        mtime_ns: Some(1_700_000_000_000_000_000),
        is_root: false,
        deleted: false,
        own_permissions: false,
        flagged: false,
        checked_out_by: None,
        modified_by: Some("Ann".into()),
        web_url: Some(format!(
            "https://contoso.sharepoint.com/sites/x/Docs/{name}"
        )),
    }
}

fn gone(id: &str) -> GraphItem {
    GraphItem {
        deleted: true,
        ..item(id, "gone")
    }
}

async fn ids(f: &Fixture) -> Vec<String> {
    let mut ids: Vec<String> = f
        .test
        .db
        .graph_items(f.library)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn tenant_round_trip_and_replaced_secret_is_returned() {
    let f = fixture().await;
    let id = Uuid::new_v4();
    let first = secret(&f, b"one").await;
    assert_eq!(
        f.test
            .db
            .put_graph_tenant(&new_tenant(&f, id, "contoso.sharepoint.com", first))
            .await
            .unwrap(),
        None,
        "a new tenant replaces nothing"
    );
    let back = f.test.db.graph_tenant(id).await.unwrap().unwrap();
    assert_eq!(back.id, id);
    assert_eq!(back.name, "Contoso");
    assert_eq!(back.host, "contoso.sharepoint.com");
    assert_eq!(back.tenant_id, TENANT_GUID);
    assert_eq!(back.client_id, CLIENT_GUID);
    assert_eq!(back.secret, first);
    assert_eq!(back.secret_expires, None);
    assert_eq!(back.set_by, f.user);
    assert_eq!(f.test.db.graph_tenants().await.unwrap().len(), 1);
    assert_eq!(f.test.db.graph_tenant(Uuid::new_v4()).await.unwrap(), None);

    // The same secret again replaces nothing; a new one returns the old for the caller to forget.
    assert_eq!(
        f.test
            .db
            .put_graph_tenant(&new_tenant(&f, id, "contoso.sharepoint.com", first))
            .await
            .unwrap(),
        None
    );
    let second = secret(&f, b"two").await;
    let mut change = new_tenant(&f, id, "contoso.sharepoint.com", second);
    change.name = "Contoso Ltd".into();
    change.secret_expires = Some(Date::from_calendar_date(2027, Month::June, 30).unwrap());
    assert_eq!(
        f.test.db.put_graph_tenant(&change).await.unwrap(),
        Some(first)
    );
    let back = f.test.db.graph_tenant(id).await.unwrap().unwrap();
    assert_eq!(back.name, "Contoso Ltd");
    assert_eq!(back.secret, second);
    assert_eq!(
        back.secret_expires,
        Some(Date::from_calendar_date(2027, Month::June, 30).unwrap())
    );
    assert_eq!(f.test.db.graph_tenants().await.unwrap().len(), 1);

    // A malformed host or GUID stores nothing.
    let third = secret(&f, b"three").await;
    let bad_host = new_tenant(&f, Uuid::new_v4(), "contoso.example.com", third);
    assert_eq!(
        f.test.db.put_graph_tenant(&bad_host).await,
        Err(AccessError::InvalidSetting)
    );
    let mut bad_guid = new_tenant(&f, Uuid::new_v4(), "fabrikam.sharepoint.com", third);
    bad_guid.tenant_id = "not-a-guid".into();
    assert_eq!(
        f.test.db.put_graph_tenant(&bad_guid).await,
        Err(AccessError::InvalidSetting)
    );
    // Another tenant cannot take a host that is taken.
    let other = new_tenant(&f, Uuid::new_v4(), "contoso.sharepoint.com", third);
    assert_eq!(
        f.test.db.put_graph_tenant(&other).await,
        Err(AccessError::Exists)
    );
    assert_eq!(f.test.db.graph_tenants().await.unwrap().len(), 1);

    // At most five tenants.
    for n in 0..4 {
        tenant(&f, &format!("t{n}.sharepoint.com")).await;
    }
    let sixth = new_tenant(&f, Uuid::new_v4(), "t9.sharepoint.com", third);
    assert_eq!(
        f.test.db.put_graph_tenant(&sixth).await,
        Err(AccessError::TooMany(5))
    );
    // A tenant at the limit can still be changed.
    assert!(
        f.test
            .db
            .put_graph_tenant(&new_tenant(&f, id, "contoso.sharepoint.com", second))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn tenant_in_use_cannot_be_removed() {
    let f = fixture().await;
    let id = tenant(&f, "contoso.sharepoint.com").await;
    let approval = f
        .test
        .db
        .approve_graph_library(&new_library(&f, id, "drive-1"))
        .await
        .unwrap();
    assert_eq!(
        f.test.db.remove_graph_tenant(id).await,
        Err(AccessError::InUse)
    );
    assert!(f.test.db.graph_tenant(id).await.unwrap().is_some());

    f.test.db.withdraw_graph_library(approval).await.unwrap();
    let kept = f.test.db.graph_tenant(id).await.unwrap().unwrap().secret;
    assert_eq!(f.test.db.remove_graph_tenant(id).await, Ok(kept));
    assert_eq!(f.test.db.graph_tenant(id).await.unwrap(), None);
    assert_eq!(
        f.test.db.remove_graph_tenant(id).await,
        Err(AccessError::NotFound)
    );
    // The secret is the caller's to forget.
    f.test.db.delete_secret(kept).await.unwrap();
}

#[tokio::test]
async fn approval_limits_and_duplicates() {
    let f = fixture().await;
    let tenant = tenant(&f, "contoso.sharepoint.com").await;
    let first = f
        .test
        .db
        .approve_graph_library(&new_library(&f, tenant, "drive-0"))
        .await
        .unwrap();
    let listed = f.test.db.graph_libraries().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, first);
    assert_eq!(listed[0].tenant, tenant);
    assert_eq!(listed[0].drive_id, "drive-0");
    assert_eq!(listed[0].site_id, "contoso.sharepoint.com,aaaa,bbbb");
    assert_eq!(listed[0].approved_by, f.user);

    // The same drive of the same tenant is approved once.
    assert_eq!(
        f.test
            .db
            .approve_graph_library(&new_library(&f, tenant, "drive-0"))
            .await,
        Err(AccessError::Exists)
    );
    // An unknown tenant is not found.
    assert_eq!(
        f.test
            .db
            .approve_graph_library(&new_library(&f, Uuid::new_v4(), "drive-x"))
            .await,
        Err(AccessError::NotFound)
    );
    // An empty drive id is refused.
    assert_eq!(
        f.test
            .db
            .approve_graph_library(&new_library(&f, tenant, ""))
            .await,
        Err(AccessError::InvalidSetting)
    );

    for n in 1..50 {
        f.test
            .db
            .approve_graph_library(&new_library(&f, tenant, &format!("drive-{n}")))
            .await
            .unwrap();
    }
    assert_eq!(
        f.test
            .db
            .approve_graph_library(&new_library(&f, tenant, "drive-50"))
            .await,
        Err(AccessError::TooMany(50))
    );
    assert_eq!(f.test.db.graph_libraries().await.unwrap().len(), 50);
    // Withdrawing makes room.
    f.test.db.withdraw_graph_library(first).await.unwrap();
    f.test
        .db
        .approve_graph_library(&new_library(&f, tenant, "drive-50"))
        .await
        .unwrap();
}

#[tokio::test]
async fn withdrawing_stops_its_libraries_and_keeps_what_they_show() {
    let f = fixture().await;
    let approval = connected(&f).await;
    let doc = document_in(&f.test, f.user, f.library, f.site, "a.txt").await;
    f.test
        .db
        .upsert_source_items(
            f.library,
            &[SourceItem {
                node: doc.into(),
                path: "a.txt".into(),
                repository_path: "a.txt".into(),
                blob_sha: Some("q10-AAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
                size: 10,
                remote_id: Some("01ABC".into()),
            }],
        )
        .await
        .unwrap();

    let stopped = f.test.db.withdraw_graph_library(approval).await.unwrap();
    assert_eq!(stopped, vec![f.library]);
    let (_, status) = f.test.db.source_of(f.library).await.unwrap().unwrap();
    assert_eq!(status.state, SourceState::NotConnected);
    assert_eq!(
        status.last_error.as_deref(),
        Some("This SharePoint library is no longer approved for ShareCraft.")
    );
    assert_eq!(f.test.db.graph_state(f.library).await.unwrap(), None);
    assert_eq!(f.test.db.source_items(f.library).await.unwrap().len(), 1);
    assert!(f.test.db.graph_libraries().await.unwrap().is_empty());
    // Withdrawing what is not approved stops nothing.
    assert!(
        f.test
            .db
            .withdraw_graph_library(approval)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn connecting_reads_back_and_needs_an_approval() {
    let f = fixture().await;
    let tenant = tenant(&f, "contoso.sharepoint.com").await;
    // No approval, no connection.
    assert_eq!(
        f.test
            .db
            .connect_graph_source(&new_source(&f, f.library), &state(Uuid::new_v4()))
            .await,
        Err(AccessError::NotFound)
    );
    assert!(f.test.db.source_of(f.library).await.unwrap().is_none());

    let approval = f
        .test
        .db
        .approve_graph_library(&new_library(&f, tenant, "drive-1"))
        .await
        .unwrap();
    f.test
        .db
        .connect_graph_source(
            &new_source(&f, f.library),
            &NewGraphState {
                approval,
                folder_id: Some("01FOLDER".into()),
                show_restricted: true,
            },
        )
        .await
        .unwrap();
    let (config, status) = f.test.db.source_of(f.library).await.unwrap().unwrap();
    assert_eq!(config.kind, SourceKind::SharePoint);
    assert_eq!(config.mode, SourceMode::ReadOnly);
    assert_eq!(config.location, None);
    assert_eq!(config.token, None);
    assert_eq!(status.state, SourceState::Connecting);
    let graph = f.test.db.graph_state(f.library).await.unwrap().unwrap();
    assert_eq!(graph.library, f.library);
    assert_eq!(graph.approval, approval);
    assert_eq!(graph.folder_id.as_deref(), Some("01FOLDER"));
    assert!(graph.show_restricted);
    assert_eq!(graph.delta_link, None);
    assert_eq!(graph.cursor, None);
    assert!(!graph.resyncing);
    assert_eq!(graph.generation, 1);

    // Connected already.
    assert_eq!(
        f.test
            .db
            .connect_graph_source(&new_source(&f, f.library), &state(approval))
            .await,
        Err(AccessError::SourceExists)
    );
    // A library that is not a SharePoint library has no Graph state.
    let other = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Other",
    )
    .await;
    assert_eq!(f.test.db.graph_state(other).await.unwrap(), None);
    // Only a SharePoint source takes Graph state, and it takes nothing else.
    let mut wrong = new_source(&f, other);
    wrong.kind = SourceKind::Github;
    assert_eq!(
        f.test
            .db
            .connect_graph_source(&wrong, &state(approval))
            .await,
        Err(AccessError::InvalidSetting)
    );
    assert_eq!(
        f.test.db.connect_source(&new_source(&f, other)).await,
        Err(AccessError::InvalidSetting)
    );
}

#[tokio::test]
async fn sharepoint_is_connected_read_only_and_may_then_be_switched_to_read_write() {
    let f = fixture().await;
    let tenant = tenant(&f, "contoso.sharepoint.com").await;
    let approval = f
        .test
        .db
        .approve_graph_library(&new_library(&f, tenant, "drive-1"))
        .await
        .unwrap();
    let mut source = new_source(&f, f.library);
    source.mode = SourceMode::ReadWrite;
    assert_eq!(
        f.test
            .db
            .connect_graph_source(&source, &state(approval))
            .await,
        Err(AccessError::InvalidSetting)
    );
    assert!(f.test.db.source_of(f.library).await.unwrap().is_none());
    // A connection is made read-only; the table takes the switch to read and write since
    // SharePoint editing (migration 0034).
    let _ = connected_second(&f, approval).await;
    let switched =
        sqlx::query("update library_sources set mode = 'read_write' where library_id = $1")
            .bind(f.library.0)
            .execute(f.test.db.test_pool())
            .await;
    assert!(switched.is_ok());
}

async fn connected_second(f: &Fixture, approval: Uuid) {
    f.test
        .db
        .connect_graph_source(&new_source(f, f.library), &state(approval))
        .await
        .unwrap();
}

#[tokio::test]
async fn delta_pages_resume_from_cursor() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    assert!(
        db.apply_graph_page(
            f.library,
            1,
            &[item("a", "a.txt"), item("b", "b.txt")],
            Some("https://graph.example/next?page=2"),
            None,
        )
        .await
        .unwrap()
    );
    let graph = db.graph_state(f.library).await.unwrap().unwrap();
    assert_eq!(
        graph.cursor.as_deref(),
        Some("https://graph.example/next?page=2")
    );
    assert_eq!(graph.delta_link, None, "the walk is not finished");
    assert_eq!(ids(&f).await, ["a", "b"]);

    // The next page resumes from the cursor and moves it on.
    assert!(
        db.apply_graph_page(
            f.library,
            1,
            &[item("c", "c.txt"), gone("a")],
            Some("https://graph.example/next?page=3"),
            None,
        )
        .await
        .unwrap()
    );
    let graph = db.graph_state(f.library).await.unwrap().unwrap();
    assert_eq!(
        graph.cursor.as_deref(),
        Some("https://graph.example/next?page=3")
    );
    assert_eq!(ids(&f).await, ["b", "c"], "a deleted item is not listed");
    // The item rows carry what was written.
    let b = db
        .graph_items(f.library)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.id == "b")
        .unwrap();
    assert_eq!(b, item("b", "b.txt"));
}

#[tokio::test]
async fn delta_link_completes_and_clears_cursor() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    db.apply_graph_page(f.library, 1, &[item("a", "a.txt")], Some("next"), None)
        .await
        .unwrap();
    assert!(
        db.apply_graph_page(
            f.library,
            1,
            &[item("b", "b.txt")],
            None,
            Some("https://graph.example/delta?token=abc"),
        )
        .await
        .unwrap()
    );
    let graph = db.graph_state(f.library).await.unwrap().unwrap();
    assert_eq!(
        graph.delta_link.as_deref(),
        Some("https://graph.example/delta?token=abc")
    );
    assert_eq!(graph.cursor, None);
    assert!(!graph.resyncing);
    assert_eq!(ids(&f).await, ["a", "b"]);
}

#[tokio::test]
async fn resync_marks_unseen_deleted_only_when_complete() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    db.apply_graph_page(
        f.library,
        1,
        &[item("a", "a.txt"), item("b", "b.txt"), item("c", "c.txt")],
        None,
        Some("delta-1"),
    )
    .await
    .unwrap();

    let generation = db.begin_graph_resync(f.library).await.unwrap();
    assert_eq!(generation, 2);
    let graph = db.graph_state(f.library).await.unwrap().unwrap();
    assert!(graph.resyncing);
    assert_eq!(graph.generation, 2);
    assert_eq!((graph.delta_link, graph.cursor), (None, None));

    // A page that does not finish the walk deletes nothing.
    assert!(
        db.apply_graph_page(f.library, 2, &[item("a", "a.txt")], Some("next"), None)
            .await
            .unwrap()
    );
    assert_eq!(ids(&f).await, ["a", "b", "c"]);
    assert!(db.graph_state(f.library).await.unwrap().unwrap().resyncing);

    // The last page: what the walk did not see is gone, and the walk is over.
    assert!(
        db.apply_graph_page(f.library, 2, &[item("c", "c.txt")], None, Some("delta-2"))
            .await
            .unwrap()
    );
    assert_eq!(ids(&f).await, ["a", "c"]);
    let graph = db.graph_state(f.library).await.unwrap().unwrap();
    assert!(!graph.resyncing);
    assert_eq!(graph.delta_link.as_deref(), Some("delta-2"));
    assert_eq!(graph.cursor, None);

    // Without a resync, a delta link deletes nothing it did not mention.
    db.apply_graph_page(f.library, 2, &[], None, Some("delta-3"))
        .await
        .unwrap();
    assert_eq!(ids(&f).await, ["a", "c"]);
}

#[tokio::test]
async fn stale_generation_writes_nothing() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    db.apply_graph_page(f.library, 1, &[item("a", "a.txt")], None, Some("delta-1"))
        .await
        .unwrap();
    db.begin_graph_resync(f.library).await.unwrap();

    // A worker still holding generation 1 is told so, and nothing it carries is kept.
    assert!(
        !db.apply_graph_page(
            f.library,
            1,
            &[item("z", "z.txt"), gone("a")],
            None,
            Some("stale"),
        )
        .await
        .unwrap()
    );
    assert_eq!(ids(&f).await, ["a"]);
    let graph = db.graph_state(f.library).await.unwrap().unwrap();
    assert_eq!(graph.delta_link, None);
    assert!(graph.resyncing);
    assert_eq!(graph.generation, 2);
    // A library with no Graph state takes nothing.
    let other = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Other",
    )
    .await;
    assert!(
        !db.apply_graph_page(other, 1, &[item("a", "a.txt")], None, Some("x"))
            .await
            .unwrap()
    );
}

async fn connect_github(f: &Fixture, library: NodeId) {
    f.test
        .db
        .connect_source(&NewSource {
            library,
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
}

#[tokio::test]
async fn remote_id_is_unique_per_library_and_null_for_other_kinds() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    let one = document_in(&f.test, f.user, f.library, f.site, "a.txt").await;
    let two = document_in(&f.test, f.user, f.library, f.site, "b.txt").await;
    let make = |node: NodeId, path: &str, remote: Option<&str>| SourceItem {
        node,
        path: path.into(),
        repository_path: path.into(),
        blob_sha: Some("q1-AAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
        size: 1,
        remote_id: remote.map(str::to_string),
    };
    db.upsert_source_items(f.library, &[make(one.into(), "a.txt", Some("01AAA"))])
        .await
        .unwrap();
    let back = db.source_items(f.library).await.unwrap();
    assert_eq!(back[0].remote_id.as_deref(), Some("01AAA"));

    // Another item cannot take the identity.
    let twice = db
        .upsert_source_items(f.library, &[make(two.into(), "b.txt", Some("01AAA"))])
        .await;
    assert!(twice.is_err());
    // Items with no identity are any number.
    db.upsert_source_items(f.library, &[make(two.into(), "b.txt", None)])
        .await
        .unwrap();
    let three = document_in(&f.test, f.user, f.library, f.site, "c.txt").await;
    db.upsert_source_items(f.library, &[make(three.into(), "c.txt", None)])
        .await
        .unwrap();
    assert_eq!(db.source_items(f.library).await.unwrap().len(), 3);
    // The same identity in another library is another file.
    let elsewhere = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Elsewhere",
    )
    .await;
    connect_github(&f, elsewhere).await;
    let four = document_in(&f.test, f.user, elsewhere, f.site, "d.txt").await;
    db.upsert_source_items(elsewhere, &[make(four.into(), "d.txt", Some("01AAA"))])
        .await
        .unwrap();

    // replace_source_item carries it as well.
    db.replace_source_item(f.library, &make(one.into(), "a.txt", Some("01ZZZ")))
        .await
        .unwrap();
    let a = db
        .source_items(f.library)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.path == "a.txt")
        .unwrap();
    assert_eq!(a.remote_id.as_deref(), Some("01ZZZ"));

    // A GitHub library's items have none.
    let github = put(
        &f.test,
        new_id(),
        NodeKind::Library,
        Some(f.site),
        f.site,
        "Github",
    )
    .await;
    connect_github(&f, github).await;
    let five = document_in(&f.test, f.user, github, f.site, "e.txt").await;
    db.upsert_source_items(github, &[make(five.into(), "e.txt", None)])
        .await
        .unwrap();
    assert_eq!(db.source_items(github).await.unwrap()[0].remote_id, None);
}

#[tokio::test]
async fn external_records_carry_the_identity_and_two_items_can_swap_places() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    let one: NodeId = document_in(&f.test, f.user, f.library, f.site, "a.txt")
        .await
        .into();
    let two: NodeId = document_in(&f.test, f.user, f.library, f.site, "b.txt")
        .await
        .into();
    let entry = |node: NodeId, path: &str, id: &str| ExternalEntry {
        node,
        path: path.into(),
        repository_path: path.into(),
        size: 1,
        mtime_ns: 1_000,
        tag: None,
        remote_id: Some(id.into()),
    };
    db.record_external_item(f.library, &entry(one, "a.txt", "01A"))
        .await
        .unwrap();
    db.record_external_item(f.library, &entry(two, "b.txt", "01B"))
        .await
        .unwrap();
    // The two swap names in the store: each recorded at the other's path, one at a time.
    db.record_external_item(f.library, &entry(one, "b.txt", "01A"))
        .await
        .unwrap();
    db.record_external_item(f.library, &entry(two, "a.txt", "01B"))
        .await
        .unwrap();
    let mut items: Vec<(String, NodeId, Option<String>)> = db
        .source_items(f.library)
        .await
        .unwrap()
        .into_iter()
        .map(|item| (item.path, item.node, item.remote_id))
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        items,
        [
            ("a.txt".to_owned(), two, Some("01B".to_owned())),
            ("b.txt".to_owned(), one, Some("01A".to_owned())),
        ]
    );
}

#[tokio::test]
async fn a_row_another_named_item_takes_over_forgets_what_was_learned_about_the_first() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    let one: NodeId = document_in(&f.test, f.user, f.library, f.site, "a.txt")
        .await
        .into();
    let two: NodeId = document_in(&f.test, f.user, f.library, f.site, "b.txt")
        .await
        .into();
    let entry = |node: NodeId, path: &str, id: &str| ExternalEntry {
        node,
        path: path.into(),
        repository_path: path.into(),
        size: 1,
        mtime_ns: 1_000,
        tag: None,
        remote_id: Some(id.into()),
    };
    db.record_external_item(f.library, &entry(one, "a.txt", "01A"))
        .await
        .unwrap();
    let tag = db.source_items(f.library).await.unwrap()[0]
        .blob_sha
        .clone()
        .unwrap();
    assert!(
        db.set_external_unavailable(one, &tag, Some(Unavailable::Flagged))
            .await
            .unwrap()
    );
    // Another item with the same content takes the path (the first is gone).
    db.record_external_item(f.library, &entry(two, "a.txt", "01B"))
        .await
        .unwrap();
    let word: Option<String> =
        sqlx::query_scalar("select unavailable from source_items where node_id = $1")
            .bind(two.0)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert_eq!(word, None, "the second item is not refused for the first");

    // The same item recorded again keeps what was learned.
    assert!(
        db.set_external_unavailable(two, &tag, Some(Unavailable::Flagged))
            .await
            .unwrap()
    );
    db.record_external_item(f.library, &entry(two, "a.txt", "01B"))
        .await
        .unwrap();
    let word: Option<String> =
        sqlx::query_scalar("select unavailable from source_items where node_id = $1")
            .bind(two.0)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert_eq!(word.as_deref(), Some("flagged"));
}

#[tokio::test]
async fn flagged_is_an_accepted_refusal() {
    let f = fixture().await;
    connected(&f).await;
    let db = &f.test.db;
    let doc = document_in(&f.test, f.user, f.library, f.site, "bad.docx").await;
    let tag = "q5-AAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    db.upsert_source_items(
        f.library,
        &[SourceItem {
            node: doc.into(),
            path: "bad.docx".into(),
            repository_path: "bad.docx".into(),
            blob_sha: Some(tag.into()),
            size: 5,
            remote_id: Some("01BAD".into()),
        }],
    )
    .await
    .unwrap();
    assert!(
        db.set_external_unavailable(doc.into(), tag, Some(Unavailable::Flagged))
            .await
            .unwrap()
    );
    let word: Option<String> =
        sqlx::query_scalar("select unavailable from source_items where node_id = $1")
            .bind(doc.0)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert_eq!(word.as_deref(), Some("flagged"));
}

#[tokio::test]
async fn a_site_purge_removes_the_graph_rows_and_leaves_the_tenant() {
    let f = fixture().await;
    let approval = connected(&f).await;
    let db = &f.test.db;
    db.apply_graph_page(f.library, 1, &[item("a", "a.txt")], None, Some("delta"))
        .await
        .unwrap();

    let now = OffsetDateTime::now_utc();
    let purged = |id: NodeId, kind: NodeKind, parent: Option<NodeId>, name: &str| NodeRow {
        id,
        kind,
        parent,
        site: f.site,
        name: name.into(),
        deleted_at: Some(now),
        deleted_by: None,
        created_by: None,
        created_at: now,
        deleted_with: (kind != NodeKind::Site).then_some(f.site),
        bin_stage: None,
        purged_at: Some(now),
    };
    db.apply_nodes(NodeChange {
        rows: &[
            purged(f.site, NodeKind::Site, None, "Site"),
            purged(f.library, NodeKind::Library, Some(f.site), "Library"),
        ],
        purge_site: Some(f.site),
        ..NodeChange::default()
    })
    .await
    .unwrap();

    for (table, sql) in [
        (
            "library_sources",
            "select count(*) from library_sources where library_id = $1",
        ),
        (
            "source_graph",
            "select count(*) from source_graph where library_id = $1",
        ),
        (
            "source_graph_items",
            "select count(*) from source_graph_items where library_id = $1",
        ),
    ] {
        let n: i64 = sqlx::query_scalar(sql)
            .bind(f.library.0)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
        assert_eq!(n, 0, "{table}");
    }
    // The organisation's tenants and approvals are not the site's.
    assert_eq!(db.graph_tenants().await.unwrap().len(), 1);
    assert_eq!(db.graph_libraries().await.unwrap()[0].id, approval);
}
