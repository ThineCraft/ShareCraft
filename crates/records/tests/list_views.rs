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
        test.db.create_personal_view(list, ann, &ann_view).await,
        Ok((ann_view.clone(), 1))
    );
    assert_eq!(
        test.db.create_personal_view(list, bob, &bob_view).await,
        Ok((bob_view.clone(), 1))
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
        .create_personal_view(list, ann, &saved)
        .await
        .unwrap();
    saved.name = "Second".into();
    assert_eq!(
        test.db
            .update_personal_view(list, ann, &saved, 1, &[])
            .await,
        Ok((saved.clone(), 2))
    );

    let mut stale = saved.clone();
    stale.name = "Stale".into();
    assert_eq!(
        test.db
            .update_personal_view(list, ann, &stale, 1, &[])
            .await,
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
            .update_personal_view(list, ann, &missing, 1, &[])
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
            .create_personal_view(list, ann, &view(format!("View {number}")))
            .await
            .unwrap();
    }

    assert_eq!(
        test.db
            .create_personal_view(list, ann, &view("View 50"))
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
        .create_personal_view(list, ann, &view("Mine"))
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
            .create_personal_view(list, ann, &view("bad/name"))
            .await,
        Err(ViewWriteError::InvalidName)
    );
}

const BASE: &str = "0123456789abcdef0123456789abcdef";
const NEWER_BASE: &str = "fedcba9876543210fedcba9876543210";

fn copy_of(parent: Option<Uuid>, name: impl Into<String>) -> ViewRecord {
    ViewRecord {
        parent,
        auto: true,
        base: Some(BASE.into()),
        ..view(name)
    }
}

/// Saves a new view and returns it as stored.
async fn create(test: &TestDb, list: Uuid, owner: UserId, view: &ViewRecord) -> ViewRecord {
    let (stored, version) = test
        .db
        .create_personal_view(list, owner, view)
        .await
        .unwrap();
    assert_eq!(version, 1);
    stored
}

#[tokio::test]
async fn one_copy_per_shared_view() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let bob = owner(&test, "Bob").await;
    let parent = Uuid::new_v4();
    let first = copy_of(Some(parent), "Open");
    let second = copy_of(Some(parent), "Open");

    let (one, two) = tokio::join!(
        test.db.create_personal_view(list, ann, &first),
        test.db.create_personal_view(list, ann, &second),
    );

    let (won, lost) = if one.is_ok() { (one, two) } else { (two, one) };
    let (winner, version) = won.unwrap();
    assert!(winner == first || winner == second);
    assert_eq!(
        lost,
        Err(ViewWriteError::CopyExists {
            view: Box::new(winner.clone()),
            version,
        })
    );
    assert_eq!(
        test.db.personal_views(list, ann).await.unwrap(),
        vec![(winner, 1)]
    );

    // Another shared view, and another person, have copies of their own.
    create(&test, list, ann, &copy_of(Some(Uuid::new_v4()), "Open two")).await;
    create(&test, list, bob, &copy_of(Some(parent), "Open")).await;
}

#[tokio::test]
async fn one_copy_of_all_items() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    // Neither a view made on purpose nor a copy of a shared view is a copy of All items.
    create(&test, list, ann, &view("Mine")).await;
    create(&test, list, ann, &copy_of(Some(Uuid::new_v4()), "Open")).await;

    let copy = create(&test, list, ann, &copy_of(None, "All items")).await;
    let mut changed = copy.clone();
    changed.page_size = 50;
    let (changed, version) = test
        .db
        .update_personal_view(list, ann, &changed, 1, &[])
        .await
        .unwrap();

    assert_eq!(
        test.db
            .create_personal_view(list, ann, &copy_of(None, "All items"))
            .await,
        Err(ViewWriteError::CopyExists {
            view: Box::new(changed),
            version,
        })
    );
}

#[tokio::test]
async fn copies_do_not_count_towards_fifty() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    create(&test, list, ann, &copy_of(None, "All items")).await;
    for number in 0..50 {
        create(&test, list, ann, &view(format!("View {number}"))).await;
    }

    create(&test, list, ann, &copy_of(Some(Uuid::new_v4()), "Open")).await;

    assert_eq!(
        test.db
            .create_personal_view(list, ann, &view("View 50"))
            .await,
        Err(ViewWriteError::TooMany)
    );
    // A view whose shared view is gone is an ordinary one, so it counts.
    assert_eq!(
        test.db
            .save_detached_copy(list, ann, &copy_of(Some(Uuid::new_v4()), "Gone"))
            .await,
        Err(ViewWriteError::TooMany)
    );
}

#[tokio::test]
async fn freed_copies_count_but_are_never_removed() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let parent = Uuid::new_v4();
    for number in 0..50 {
        create(&test, list, ann, &view(format!("View {number}"))).await;
    }
    create(&test, list, ann, &copy_of(Some(parent), "Open")).await;

    test.db
        .clear_personal_view_parent(list, parent)
        .await
        .unwrap();

    let views = test.db.personal_views(list, ann).await.unwrap();
    assert_eq!(views.len(), 51);
    let (first, _) = views
        .iter()
        .find(|(view, _)| view.name == "View 0")
        .unwrap();
    assert!(
        test.db
            .delete_personal_view(list, ann, first.id)
            .await
            .unwrap()
    );
    assert_eq!(
        test.db
            .create_personal_view(list, ann, &view("One more"))
            .await,
        Err(ViewWriteError::TooMany)
    );
}

#[tokio::test]
async fn a_taken_name_gets_mine() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let copy = |name: &str| copy_of(Some(Uuid::new_v4()), name);
    create(&test, list, ann, &view("Open")).await;

    for expected in ["Open (mine)", "Open (mine 2)", "Open (mine 3)"] {
        let stored = create(&test, list, ann, &copy("Open")).await;
        assert_eq!(stored.name, expected);
    }
    // Names compare exactly, as the unique constraint compares them.
    assert_eq!(create(&test, list, ann, &copy("open")).await.name, "open");
    // The row's own name column agrees with the stored view.
    let names: Vec<String> = sqlx::query_scalar(
        "select body ->> 'name' from list_personal_views where name <> body ->> 'name'",
    )
    .fetch_all(test.db.test_pool())
    .await
    .unwrap();
    assert!(names.is_empty());

    // The limit counts characters, not bytes, and a shortened name keeps whole characters.
    let long = "\u{1F600}".repeat(120);
    create(&test, list, ann, &view(long.clone())).await;
    let shortened = create(&test, list, ann, &copy(&long)).await;
    assert_eq!(
        shortened.name,
        format!("{} (mine)", "\u{1F600}".repeat(113))
    );
    assert_eq!(shortened.name.chars().count(), 120);
    let again = create(&test, list, ann, &copy(&long)).await;
    assert_eq!(again.name, format!("{} (mine 2)", "\u{1F600}".repeat(111)));
    for name in [&shortened.name, &again.name] {
        assert_eq!(records::validate_node_name(name).unwrap(), name);
    }

    // A view made on purpose is refused as before.
    assert_eq!(
        test.db.create_personal_view(list, ann, &view("Open")).await,
        Err(ViewWriteError::NameTaken)
    );
}

#[tokio::test]
async fn a_name_taken_while_the_copy_is_made_gets_mine() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let other = create(&test, list, ann, &view("Other")).await;
    // Another tab has renamed a view to "Open", but has not committed yet.
    let mut rename = test.db.test_pool().begin().await.unwrap();
    sqlx::query("update list_personal_views set name = 'Open' where id = $1")
        .bind(other.id)
        .execute(&mut *rename)
        .await
        .unwrap();

    let copy = copy_of(None, "Open");
    let (made, ()) = tokio::join!(create(&test, list, ann, &copy), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        rename.commit().await.unwrap();
    });

    assert_eq!(made.name, "Open (mine)");
}

#[tokio::test]
async fn update_keeps_auto_and_parent() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let parent = Uuid::new_v4();
    let copy = create(&test, list, ann, &copy_of(Some(parent), "Open")).await;

    let mut sent = copy.clone();
    sent.auto = false;
    sent.parent = None;
    sent.base = Some(NEWER_BASE.into());
    sent.page_size = 100;
    let (stored, version) = test
        .db
        .update_personal_view(list, ann, &sent, 1, &[parent])
        .await
        .unwrap();
    assert_eq!(version, 2);
    assert_eq!(
        stored,
        ViewRecord {
            auto: true,
            parent: Some(parent),
            ..sent
        }
    );

    let ordinary = ViewRecord {
        base: Some(BASE.into()),
        ..view("Mine")
    };
    let ordinary = create(&test, list, ann, &ordinary).await;
    assert!(ordinary.base.is_none());
    let sent = ViewRecord {
        id: ordinary.id,
        ..copy_of(Some(parent), "Mine too")
    };
    let (changed, _) = test
        .db
        .update_personal_view(list, ann, &sent, 1, &[parent])
        .await
        .unwrap();
    assert_eq!(
        changed,
        ViewRecord {
            name: "Mine too".into(),
            ..ordinary
        }
    );
    let views = test.db.personal_views(list, ann).await.unwrap();
    assert_eq!(views, vec![(changed, 2), (stored, 2)]);
}

#[tokio::test]
async fn saving_an_orphaned_copy_makes_it_ordinary() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    for number in 0..50 {
        create(&test, list, ann, &view(format!("View {number}"))).await;
    }
    let left = create(&test, list, ann, &copy_of(Some(Uuid::new_v4()), "Open")).await;

    // It becomes the fifty-first ordinary view, and is saved all the same.
    let (stored, version) = test
        .db
        .update_personal_view(list, ann, &left, 1, &[Uuid::new_v4()])
        .await
        .unwrap();

    assert_eq!(version, 2);
    assert_eq!(
        stored,
        ViewRecord {
            id: left.id,
            ..view("Open")
        }
    );
    assert!(
        test.db
            .personal_views(list, ann)
            .await
            .unwrap()
            .contains(&(stored, 2))
    );
    // A copy of All items has no shared view to lose.
    let all = create(&test, list, ann, &copy_of(None, "All items")).await;
    let (all, _) = test
        .db
        .update_personal_view(list, ann, &all, 1, &[])
        .await
        .unwrap();
    assert!(all.auto);
}

#[tokio::test]
async fn a_copy_of_a_missing_view_is_ordinary() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    create(&test, list, ann, &view("Open")).await;

    let copy = copy_of(Some(Uuid::new_v4()), "Open");
    let (stored, version) = test.db.save_detached_copy(list, ann, &copy).await.unwrap();

    assert_eq!(version, 1);
    assert_eq!(
        stored,
        ViewRecord {
            id: copy.id,
            ..view("Open (mine)")
        }
    );
    // It is not the copy of All items, which also has no parent.
    create(&test, list, ann, &copy_of(None, "All items")).await;
}

#[tokio::test]
async fn deleting_a_shared_view_frees_its_copies() {
    let test = TestDb::create().await;
    let list = list(&test).await;
    let ann = owner(&test, "Ann").await;
    let bob = owner(&test, "Bob").await;
    let parent = Uuid::new_v4();
    let anns = create(&test, list, ann, &copy_of(Some(parent), "Open")).await;
    let bobs = create(&test, list, bob, &copy_of(Some(parent), "Open")).await;
    let made = ViewRecord {
        parent: Some(parent),
        ..view("On purpose")
    };
    let made = create(&test, list, bob, &made).await;
    let other = create(&test, list, bob, &copy_of(Some(Uuid::new_v4()), "Closed")).await;

    test.db
        .clear_personal_view_parent(list, parent)
        .await
        .unwrap();

    let freed = |view: ViewRecord| ViewRecord {
        parent: None,
        auto: false,
        base: None,
        ..view
    };
    assert_eq!(
        test.db.personal_views(list, ann).await.unwrap(),
        vec![(freed(anns), 2)]
    );
    let bob_views = test.db.personal_views(list, bob).await.unwrap();
    assert_eq!(bob_views.len(), 3);
    for expected in [(freed(bobs), 2), (freed(made), 2), (other, 1)] {
        assert!(bob_views.contains(&expected), "{expected:?}");
    }
    let marks: i64 = sqlx::query_scalar(
        "select count(*) from list_personal_views where version = 2 and body ?| array['auto', 'base']",
    )
    .fetch_one(test.db.test_pool())
    .await
    .unwrap();
    assert_eq!(marks, 0);
}
