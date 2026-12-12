#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::{NodeId, UserId};
use common::{raw_node, user};
use records::test_support::TestDb;
use records::{NodeKind, ViewWriteError};
use revisions::{ViewMode, ViewRecord};
use serde_json::json;
use uuid::Uuid;

fn view(name: impl Into<String>) -> ViewRecord {
    ViewRecord {
        id: Uuid::new_v4(),
        name: name.into(),
        parent: None,
        columns: Vec::new(),
        filters: Vec::new(),
        sort: Vec::new(),
        page_size: 25,
        mode: ViewMode::Table,
        kanban: None,
        pinned: Vec::new(),
        auto: false,
        base: None,
        chips: None,
    }
}

async fn list(test: &TestDb) -> Uuid {
    let site = Uuid::new_v4();
    let list = Uuid::new_v4();
    let content_type = Uuid::new_v4();
    raw_node(
        test,
        NodeId(site),
        NodeKind::Site,
        None,
        NodeId(site),
        "Team",
        false,
    )
    .await;
    raw_node(
        test,
        NodeId(list),
        NodeKind::List,
        Some(NodeId(site)),
        NodeId(site),
        "Orders",
        false,
    )
    .await;
    sqlx::query(
        "insert into content_types \
             (id, name, description, version, record, created_at, created_by) \
         values ($1, 'Order', '', 1, $2, '2026-12-03T12:00:00Z', $3)",
    )
    .bind(content_type)
    .bind(json!({}))
    .bind(json!({"id": "ann", "name": "Ann"}))
    .execute(test.db.test_pool())
    .await
    .unwrap();
    sqlx::query("insert into lists (id, site, content_type) values ($1, $2, $3)")
        .bind(list)
        .bind(site)
        .bind(content_type)
        .execute(test.db.test_pool())
        .await
        .unwrap();
    list
}

async fn owner(test: &TestDb, name: &str) -> UserId {
    user(test, name, false).await.id
}

#[tokio::test]
async fn personal_views_are_per_owner() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let bob = owner(&test, "Bob").await;
    let ann_view = view("My view");
    let bob_view = view("My view");

    assert_eq!(
        test.db.save_personal_view(list, ann, &ann_view, None).await,
        Ok(1)
    );
    assert_eq!(
        test.db.save_personal_view(list, bob, &bob_view, None).await,
        Ok(1)
    );
    assert_eq!(
        test.db.personal_views(list, ann).await.unwrap(),
        vec![(ann_view, 1)]
    );
    assert_eq!(
        test.db.personal_views(list, bob).await.unwrap(),
        vec![(bob_view, 1)]
    );
}

#[tokio::test]
async fn stale_personal_version_is_changed() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let mut saved = view("First");
    test.db
        .save_personal_view(list, ann, &saved, None)
        .await
        .unwrap();
    saved.name = "Second".into();
    assert_eq!(
        test.db.save_personal_view(list, ann, &saved, Some(1)).await,
        Ok(2)
    );

    let mut stale = saved.clone();
    stale.name = "Stale".into();
    assert_eq!(
        test.db.save_personal_view(list, ann, &stale, Some(1)).await,
        Err(ViewWriteError::Changed(2))
    );
    assert_eq!(
        test.db.personal_views(list, ann).await.unwrap(),
        vec![(saved, 2)]
    );
}

#[tokio::test]
async fn missing_personal_view_update_is_not_found() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let missing = view("Missing");

    assert_eq!(
        test.db
            .save_personal_view(list, ann, &missing, Some(1))
            .await,
        Err(ViewWriteError::NotFound)
    );
}

#[tokio::test]
async fn fifty_first_personal_view_is_too_many() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    for number in 0..50 {
        test.db
            .save_personal_view(list, ann, &view(format!("View {number}")), None)
            .await
            .unwrap();
    }

    assert_eq!(
        test.db
            .save_personal_view(list, ann, &view("View 50"), None)
            .await,
        Err(ViewWriteError::TooMany)
    );
}

#[tokio::test]
async fn personal_views_go_with_the_list() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    test.db
        .save_personal_view(list, ann, &view("Mine"), None)
        .await
        .unwrap();

    sqlx::query("delete from lists where id = $1")
        .bind(list)
        .execute(test.db.test_pool())
        .await
        .unwrap();

    assert!(test.db.personal_views(list, ann).await.unwrap().is_empty());
}

#[tokio::test]
async fn bad_personal_view_name_is_refused() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;

    assert_eq!(
        test.db
            .save_personal_view(list, ann, &view("bad/name"), None)
            .await,
        Err(ViewWriteError::InvalidName)
    );
}
