//! Lookup shown text follows the looked-up item (D220): a rename in the target list reaches the
//! lists that look the item up, but never Git.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, TestServer, TestUser, spawn_server_config_without_workers};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::lists::migrate::advance;
use server::lists::shown;
use uuid::Uuid;

async fn call(
    site: &Site,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = site.http(Some(user)).request(method, site.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
}

fn field(column: Uuid) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    })
}

fn text_kind() -> Value {
    json!({ "kind": "text", "multiline": false, "max_length": 255 })
}

async fn new_column(site: &Site, root: &TestUser, id: Uuid, name: &str, kind: Value) {
    let (status, body) = call(
        site,
        root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": id, "name": name, "description": "", "group": "General", "kind": kind
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn new_site(site: &Site, root: &TestUser, name: &str) -> String {
    let (status, body) = call(
        site,
        root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

async fn new_list(
    site: &Site,
    root: &TestUser,
    in_site: &str,
    name: &str,
    columns: &[Uuid],
) -> (Uuid, Uuid) {
    let content_type = Uuid::new_v4();
    let (status, body) = call(
        site,
        root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type, "name": name, "description": "", "parent": null,
            "fields": columns.iter().map(|column| field(*column)).collect::<Vec<_>>(),
            "groups": [], "changes": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, list) = call(
        site,
        root,
        Method::POST,
        &format!("/api/sites/{in_site}/lists"),
        Some(json!({ "name": name, "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    (
        content_type,
        Uuid::parse_str(list["id"].as_str().unwrap()).unwrap(),
    )
}

/// Products (name, note) and orders that look a product up by its name.
struct World {
    server: TestServer,
    root: TestUser,
    products: Uuid,
    product_type: Uuid,
    orders: Uuid,
    name: Uuid,
    note: Uuid,
    lookup: Uuid,
    product_items: Vec<Uuid>,
    order_items: Vec<Uuid>,
}

/// One order for each product name. The orders are in the products' own site, or in another one.
async fn world(orders_elsewhere: bool, names: &[&str]) -> World {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let root = server.admin("Root").await;
    let catalog = new_site(&server, &root, "Catalog").await;
    let sales = if orders_elsewhere {
        new_site(&server, &root, "Sales").await
    } else {
        catalog.clone()
    };
    let (name, note, title, lookup) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    new_column(&server, &root, name, "Name", text_kind()).await;
    new_column(&server, &root, note, "Note", text_kind()).await;
    new_column(&server, &root, title, "Title", text_kind()).await;
    let (product_type, products) =
        new_list(&server, &root, &catalog, "Products", &[name, note]).await;
    new_column(
        &server,
        &root,
        lookup,
        "Product",
        json!({ "kind": "lookup", "list": products, "shown": name }),
    )
    .await;
    let (_, orders) = new_list(&server, &root, &sales, "Orders", &[title, lookup]).await;
    let mut product_items = Vec::new();
    let mut order_items = Vec::new();
    for shown in names {
        let (status, product) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/lists/{products}/items"),
            Some(json!({ "values": { (name.to_string()): shown }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{product}");
        let product = Uuid::parse_str(product["item"]["id"].as_str().unwrap()).unwrap();
        let (status, order) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/lists/{orders}/items"),
            Some(json!({
                "values": {
                    (title.to_string()): format!("Order for {shown}"),
                    (lookup.to_string()): { "id": product, "list": products, "shown": shown }
                },
                "groups": {}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{order}");
        product_items.push(product);
        order_items.push(Uuid::parse_str(order["item"]["id"].as_str().unwrap()).unwrap());
    }
    World {
        server,
        root,
        products,
        product_type,
        orders,
        name,
        note,
        lookup,
        product_items,
        order_items,
    }
}

impl World {
    /// Saves a product with these values (a name, or a note) over what it is.
    async fn change_product(&self, index: usize, values: Value) {
        let path = format!(
            "/api/lists/{}/items/{}",
            self.products, self.product_items[index]
        );
        let (status, current) = call(&self.server, &self.root, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{current}");
        let mut merged = current["item"]["values"].clone();
        for (key, value) in values.as_object().unwrap() {
            merged[key] = value.clone();
        }
        let (status, saved) = call(
            &self.server,
            &self.root,
            Method::PUT,
            &path,
            Some(json!({ "version": current["version"], "values": merged, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
    }

    /// The orders sorted by their product column, as `(order, shown text)`.
    async fn orders_by_product(&self) -> Vec<(Uuid, String)> {
        let (status, answer) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/query", self.orders),
            Some(json!({
                "sort": [{ "column": self.lookup, "descending": false }],
                "offset": 0, "limit": 25, "tz": "UTC"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    Uuid::parse_str(item["id"].as_str().unwrap()).unwrap(),
                    item["values"][self.lookup.to_string()]["shown"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect()
    }

    async fn jobs(&self) -> i64 {
        sqlx::query_scalar("select count(*) from shown_text_jobs")
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    /// Runs the worker's shown-text pass the way a tick does.
    async fn refresh(&self) {
        shown::run_cycle(&self.server.app_state().await).await;
    }
}

#[tokio::test]
async fn renamed_product_updates_orders_shown_text() {
    let w = world(false, &["Desk", "Chair", "Lamp"]).await;
    assert_eq!(
        w.orders_by_product().await,
        vec![
            (w.order_items[1], "Chair".to_owned()),
            (w.order_items[0], "Desk".to_owned()),
            (w.order_items[2], "Lamp".to_owned()),
        ]
    );
    assert_eq!(w.jobs().await, 0);

    w.change_product(0, json!({ (w.name.to_string()): "Zebra desk" }))
        .await;
    assert_eq!(w.jobs().await, 1, "the rename queues one job");
    w.refresh().await;

    assert_eq!(w.jobs().await, 0);
    assert_eq!(
        w.orders_by_product().await,
        vec![
            (w.order_items[1], "Chair".to_owned()),
            (w.order_items[2], "Lamp".to_owned()),
            (w.order_items[0], "Zebra desk".to_owned()),
        ],
        "sorting by Product follows the new name"
    );
}

#[tokio::test]
async fn changing_another_column_queues_nothing() {
    let w = world(false, &["Desk"]).await;
    w.change_product(0, json!({ (w.note.to_string()): "Oak" }))
        .await;
    assert_eq!(w.jobs().await, 0);
}

#[tokio::test]
async fn shown_text_on_another_site_updates() {
    let w = world(true, &["Desk", "Chair", "Lamp"]).await;

    w.change_product(1, json!({ (w.name.to_string()): "Armchair" }))
        .await;
    w.refresh().await;

    let shown: Vec<String> = w
        .orders_by_product()
        .await
        .into_iter()
        .map(|(_, shown)| shown)
        .collect();
    assert_eq!(shown, ["Armchair", "Desk", "Lamp"]);
}

#[tokio::test]
async fn deleting_and_restoring_a_product_queues_a_refresh() {
    let w = world(false, &["Desk"]).await;
    let path = format!("/api/lists/{}/items/{}", w.products, w.product_items[0]);
    let (_, current) = call(&w.server, &w.root, Method::GET, &path, None).await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!("{path}?version={}", current["version"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(w.jobs().await, 1);
    w.refresh().await;
    assert_eq!(w.jobs().await, 0);

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!(
            "/api/lists/{}/bin/{}/restore",
            w.products, w.product_items[0]
        ),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(w.jobs().await, 1);
}

#[tokio::test]
async fn git_keeps_the_old_shown_text() {
    let w = world(true, &["Desk"]).await;

    w.change_product(0, json!({ (w.name.to_string()): "Zebra desk" }))
        .await;
    w.refresh().await;

    assert_eq!(
        w.orders_by_product().await,
        vec![(w.order_items[0], "Zebra desk".to_owned())]
    );
    let stored = w
        .server
        .store()
        .read_item(w.orders, w.order_items[0])
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.values[&w.lookup.to_string()]["shown"],
        "Desk",
        "the item in Git is as it was saved"
    );
}

#[tokio::test]
async fn whole_list_refresh_after_shown_column_replaced() {
    let w = world(false, &["10", "20", "30"]).await;
    let state = w.server.app_state().await;
    let amount = Uuid::new_v4();
    new_column(
        &w.server,
        &w.root,
        amount,
        "Amount",
        json!({ "kind": "currency", "code": "EUR", "decimals": 2 }),
    )
    .await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.product_type),
        Some(json!({
            "version": 1,
            "fields": [field(amount), field(w.note)],
            "replaced": [{ "old": w.name, "new": amount }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(w.jobs().await, 0, "nothing to refresh before the switch");

    for _ in 0..2000 {
        if !advance(&state).await.unwrap() {
            break;
        }
    }
    assert!(w.jobs().await > 0, "the switch queues a whole-list job");
    w.refresh().await;
    assert_eq!(w.jobs().await, 0);

    // The orders show what the products' new column holds, in its own form.
    let table: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
        .bind(w.products)
        .fetch_one(w.server.records_db().test_pool())
        .await
        .unwrap();
    let physical: String = sqlx::query_scalar(
        "select physical from list_column_map where list_id = $1 and column_id = $2",
    )
    .bind(w.products)
    .bind(amount)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    let held: Vec<(Uuid, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select id, {physical}::text from lt_{table} order by id"
    )))
    .fetch_all(w.server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(held.len(), 3);
    let orders = w.orders_by_product().await;
    assert_eq!(orders.len(), 3);
    for (product, order) in w.product_items.iter().zip(&w.order_items) {
        let expected = held
            .iter()
            .find(|(id, _)| id == product)
            .and_then(|(_, text)| text.clone())
            .unwrap();
        assert!(expected.ends_with(".0000"), "{expected}");
        let shown = &orders.iter().find(|(id, _)| id == order).unwrap().1;
        assert_eq!(*shown, expected);
    }
}

// ---- review round 1 ----

impl World {
    async fn table_of(&self, list: Uuid) -> String {
        let number: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
            .bind(list)
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap();
        format!("lt_{number}")
    }

    async fn physical_of(&self, list: Uuid, column: Uuid) -> String {
        sqlx::query_scalar(
            "select physical from list_column_map where list_id = $1 and column_id = $2",
        )
        .bind(list)
        .bind(column)
        .fetch_one(self.server.records_db().test_pool())
        .await
        .unwrap()
    }

    /// A new order for the product at `index`, with a forged shown text; the answer's shown text.
    async fn new_order_for(&self, index: usize) -> String {
        let (status, saved) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/items", self.orders),
            Some(json!({
                "values": { (self.lookup.to_string()): {
                    "id": self.product_items[index], "list": self.products, "shown": "forged"
                } },
                "groups": {}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        saved["item"]["values"][self.lookup.to_string()]["shown"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// What the product at `index` holds in `column`, as text.
    async fn product_text(&self, index: usize, column: Uuid) -> String {
        let table = self.table_of(self.products).await;
        let physical = self.physical_of(self.products, column).await;
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {physical}::text from {table} where id = $1"
        )))
        .bind(self.product_items[index])
        .fetch_one(self.server.records_db().test_pool())
        .await
        .unwrap()
    }

    async fn settle(&self) {
        let state = self.server.app_state().await;
        for _ in 0..2000 {
            if !advance(&state).await.unwrap() {
                return;
            }
        }
        panic!("the migrations never stopped working");
    }

    async fn replace_name(&self, version: u32, old: Uuid, new: Uuid) {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::PUT,
            &format!("/api/types/{}", self.product_type),
            Some(json!({
                "version": version,
                "fields": [field(new), field(self.note)],
                "replaced": [{ "old": old, "new": new }],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

fn currency_kind() -> Value {
    json!({ "kind": "currency", "code": "EUR", "decimals": 2 })
}

#[tokio::test]
async fn a_save_during_a_batch_is_not_overwritten() {
    let w = world(false, &["Desk", "Chair"]).await;
    let db = w.server.records_db();
    let pool = db.test_pool();
    let (orders, order_column) = (
        w.table_of(w.orders).await,
        w.physical_of(w.orders, w.lookup).await,
    );
    let (products, name_column) = (
        w.table_of(w.products).await,
        w.physical_of(w.products, w.name).await,
    );
    // The target's text changes behind the job's back, so the first order is due a refresh.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {products} set {name_column} = 'Zebra' where id = $1"
    )))
    .bind(w.product_items[0])
    .execute(pool)
    .await
    .unwrap();
    let using = db.lookup_uses(w.products).await.unwrap().remove(0);
    let source = db.shown_source(w.products, w.name).await.unwrap().unwrap();

    // A save moves the first order to the other product and holds its row until it commits.
    let mut save = pool.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {orders} set {order_column} = $2, {order_column}_shown = 'Chair' where id = $1"
    )))
    .bind(w.order_items[0])
    .bind(w.product_items[1])
    .execute(&mut *save)
    .await
    .unwrap();
    let batch = {
        let db = db.clone();
        tokio::spawn(async move { db.refresh_shown_batch(&using, &source, None, 10).await })
    };
    // The batch read the row as it was and waits for the save's lock (its own limit is 2 s).
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    save.commit().await.unwrap();

    assert_eq!(batch.await.unwrap().unwrap(), 0, "the moved row is skipped");
    let row: (Uuid, String) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {order_column}, {order_column}_shown from {orders} where id = $1"
    )))
    .bind(w.order_items[0])
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(row, (w.product_items[1], "Chair".to_owned()));
}

#[tokio::test]
async fn a_lookup_saved_after_the_shown_column_was_replaced() {
    let w = world(false, &["10"]).await;
    let amount = Uuid::new_v4();
    new_column(&w.server, &w.root, amount, "Amount", currency_kind()).await;
    w.replace_name(1, w.name, amount).await;
    w.settle().await;

    let shown = w.new_order_for(0).await;

    assert_eq!(shown, w.product_text(0, amount).await);
    assert_eq!(shown, "10.0000");
}

#[tokio::test]
async fn a_lookup_saved_after_two_replacements_of_the_shown_column() {
    let w = world(false, &["10"]).await;
    let (number, amount) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(
        &w.server,
        &w.root,
        number,
        "Number",
        json!({ "kind": "number", "decimals": null, "min": null, "max": null }),
    )
    .await;
    new_column(&w.server, &w.root, amount, "Amount", currency_kind()).await;
    w.replace_name(1, w.name, number).await;
    w.settle().await;
    w.replace_name(2, number, amount).await;
    w.settle().await;

    let shown = w.new_order_for(0).await;

    assert_eq!(shown, w.product_text(0, amount).await);
    assert_eq!(shown, "10.0000");
}

#[tokio::test]
async fn a_lookup_saved_after_the_gallery_replaced_the_shown_column() {
    let w = world(false, &["10"]).await;
    let (status, changed) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/columns/{}", w.name),
        Some(json!({ "kind": currency_kind() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let amount = Uuid::parse_str(changed["column"]["id"].as_str().unwrap()).unwrap();
    w.settle().await;

    let shown = w.new_order_for(0).await;

    assert_eq!(shown, w.product_text(0, amount).await);
    assert_eq!(shown, "10.0000");
    // The existing order is refreshed too.
    w.refresh().await;
    assert_eq!(w.orders_by_product().await[0].1, "10.0000");
}

#[tokio::test]
async fn a_rebuilt_list_gets_fresh_shown_text_again() {
    let w = world(true, &["Desk"]).await;
    w.change_product(0, json!({ (w.name.to_string()): "Zebra desk" }))
        .await;
    w.refresh().await;
    assert_eq!(w.orders_by_product().await[0].1, "Zebra desk");

    // The orders' table is lost and rebuilt from Git, which holds the text they were saved with.
    let table = w.table_of(w.orders).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table if exists {table} cascade"
    )))
    .execute(w.server.records_db().test_pool())
    .await
    .unwrap();
    let state = w.server.app_state().await;
    server::lists::reconcile::repair_list(&state, w.orders)
        .await
        .unwrap();
    assert_eq!(w.orders_by_product().await[0].1, "Desk");
    assert_eq!(w.jobs().await, 1, "the repair queues a refresh");

    w.refresh().await;

    assert_eq!(w.jobs().await, 0);
    assert_eq!(w.orders_by_product().await[0].1, "Zebra desk");
}
