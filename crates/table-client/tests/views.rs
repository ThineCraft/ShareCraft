//! Views that save themselves, tested through the JSON the page and the client exchange.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::{Value, json};
use table_client::table::Table;
use table_core::{ResolvedType, ViewRecord, fields_fingerprint};
use uuid::Uuid;

const SUPPLIER: u128 = 11;
const STATUS: u128 = 12;
const AMOUNT: u128 = 13;
const SECRET: u128 = 14;
/// Number fields 15 to 18 follow the others, so six fields can be sorted.
const EXTRA: u128 = 15;
/// A field of the repeating group.
const PRODUCT: u128 = 21;
/// A field the list no longer has.
const GONE: u128 = 99;

const OPEN: u128 = 100;
const CLOSED: u128 = 101;
const MINE: u128 = 200;
const COPY: u128 = 300;

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn field(number: u128, name: &str, kind: Value, hidden: bool) -> Value {
    json!({
        "column": {
            "schema": 1, "id": id(number), "level": "org", "name": name, "description": "",
            "group": "General", "kind": kind,
            "created": { "at": "2026-12-01T00:00:00Z", "by": { "id": "ann", "name": "Ann" } },
            "changed": null
        },
        "uses": {
            "column": id(number), "required": false, "hidden": hidden, "default": null,
            "read_only": false, "indexed": false, "unique": false
        }
    })
}

fn resolved() -> Value {
    let text = json!({ "kind": "text", "multiline": false, "max_length": 255 });
    let number = json!({ "kind": "number", "decimals": null, "min": null, "max": null });
    let status = json!({
        "kind": "choice", "multiple": false,
        "choices": [{ "value": "Open", "colour": null }, { "value": "Closed", "colour": null }]
    });
    let mut fields = vec![
        field(SUPPLIER, "Supplier", text.clone(), false),
        field(STATUS, "Status", status, false),
        field(AMOUNT, "Amount", number.clone(), false),
        field(SECRET, "Secret", text.clone(), true),
    ];
    fields
        .extend((EXTRA..EXTRA + 4).map(|n| field(n, &format!("Extra {n}"), number.clone(), false)));
    json!({
        "id": id(1), "version": 1, "chain": [],
        "root": {
            "id": id(2), "name": "Item", "repeating": false, "fields": fields,
            "groups": [{
                "id": id(3), "name": "Lines", "repeating": true,
                "fields": [field(PRODUCT, "Product", text, false)], "groups": []
            }]
        }
    })
}

fn column(number: u128) -> Value {
    json!({ "column": id(number), "width": null })
}

fn view(number: u128, name: &str) -> Value {
    json!({
        "id": id(number), "name": name, "parent": null,
        "columns": [column(SUPPLIER), column(PRODUCT), column(STATUS), column(AMOUNT)],
        "filters": [], "sort": [], "page_size": 50, "mode": "table", "kanban": null, "pinned": []
    })
}

fn with(mut view: Value, changes: Value) -> Value {
    for (key, value) in changes.as_object().unwrap() {
        view[key] = value.clone();
    }
    view
}

fn fingerprint(view: &Value) -> String {
    serde_json::from_value::<ViewRecord>(view.clone())
        .unwrap()
        .fingerprint()
}

/// The person's automatic copy of "Open orders", with a page size of its own.
fn copy() -> Value {
    with(
        view(COPY, "Open orders (mine)"),
        json!({
            "parent": id(OPEN), "auto": true, "base": fingerprint(&view(OPEN, "Open orders")),
            "page_size": 25
        }),
    )
}

fn own() -> Value {
    with(
        view(MINE, "Mine"),
        json!({ "parent": id(OPEN), "page_size": 100 }),
    )
}

fn answer(own: Vec<(Value, i32)>) -> Value {
    json!({
        "shared": [view(OPEN, "Open orders"), view(CLOSED, "Closed orders")],
        "personal": own.into_iter()
            .map(|(view, version)| json!({ "view": view, "version": version }))
            .collect::<Vec<_>>(),
        "default_view": null, "views_version": 7, "can_manage": false
    })
}

#[derive(Clone, Debug)]
struct Sent {
    number: u64,
    request: Value,
    keepalive: bool,
}

impl Sent {
    fn name(&self) -> &str {
        self.request["request"].as_str().unwrap()
    }
}

/// The page: it passes events in, keeps the last screen, and collects what it is told to do.
struct Page {
    table: Table,
    screen: Value,
    sent: Vec<Sent>,
    effects: Vec<Value>,
    /// Whether the rows were asked for since the last look.
    reloaded: bool,
    ids: u128,
}

impl Page {
    fn new(manage: bool) -> Self {
        let config = json!({
            "resolved": resolved(),
            "can": { "add": true, "edit": true, "delete": false, "manage": manage },
            "today": "2026-12-11"
        });
        Self {
            table: Table::from_json(&config.to_string()).unwrap(),
            screen: Value::Null,
            sent: Vec::new(),
            effects: Vec::new(),
            reloaded: false,
            ids: 9000,
        }
    }

    /// A page with `own` views loaded and `remembered` shown.
    fn open(manage: bool, own: Vec<(Value, i32)>, remembered: Option<u128>) -> Self {
        Self::open_with(manage, answer(own), remembered)
    }

    fn open_with(manage: bool, answer: Value, remembered: Option<u128>) -> Self {
        let mut page = Self::new(manage);
        page.event(json!({ "event": "started", "remembered": remembered.map(id) }));
        let load = page.only_request("load_views");
        page.answer(&load, 200, answer);
        page
    }

    fn raw(&mut self, event: &Value) {
        let update: Value =
            serde_json::from_str(&self.table.handle_text(&event.to_string())).unwrap();
        if !update["screen"].is_null() {
            self.screen = update["screen"]["views"].clone();
        }
        for effect in update["effects"].as_array().unwrap() {
            if effect["request"]["request"] == "run_query" {
                // What the rows do is tested apart.
                self.reloaded = true;
            } else if effect["effect"] == "send" {
                self.sent.push(Sent {
                    number: effect["number"].as_u64().unwrap(),
                    request: effect["request"].clone(),
                    keepalive: effect["keepalive"].as_bool().unwrap(),
                });
            } else {
                self.effects.push(effect.clone());
            }
        }
    }

    /// Sends an event with a fresh identifier, as the page does.
    fn event(&mut self, mut event: Value) {
        self.ids += 1;
        event["new_id"] = json!(id(self.ids));
        self.raw(&event);
    }

    fn named(&mut self, event: &str) {
        self.event(json!({ "event": event }));
    }

    fn answer(&mut self, to: &Sent, status: u16, body: Value) {
        self.event(
            json!({ "event": "answered", "number": to.number, "status": status, "body": body }),
        );
    }

    /// Answers a save of an own view as the server does: stored under `id` at `version`.
    fn stored(&mut self, to: &Sent, stored_id: u128, version: i32) {
        let view = with(to.request["view"].clone(), json!({ "id": id(stored_id) }));
        self.answer(to, 200, json!({ "view": view, "version": version }));
    }

    fn take(&mut self) -> Vec<Sent> {
        std::mem::take(&mut self.sent)
    }

    fn take_reload(&mut self) -> bool {
        std::mem::take(&mut self.reloaded)
    }

    fn effects(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.effects)
    }

    fn said(&mut self) -> Vec<String> {
        self.effects()
            .iter()
            .filter(|effect| effect["effect"] == "say")
            .map(|effect| effect["text"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The one request sent since the last look, which must be a `name`.
    fn only_request(&mut self, name: &str) -> Sent {
        let sent = self.take();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].name(), name);
        sent[0].clone()
    }

    fn nothing_sent(&mut self) {
        let sent = self.take();
        assert!(sent.is_empty(), "{sent:?}");
    }

    fn width(&mut self, column: u128, px: u32) {
        self.event(json!({ "event": "set_width", "column": id(column), "px": px }));
    }

    fn page_size(&mut self, size: u16) {
        self.event(json!({ "event": "set_page_size", "size": size }));
    }

    fn show(&mut self, view: Option<u128>) {
        self.event(json!({ "event": "open_view", "id": view.map(id) }));
    }

    fn save(&self) -> &str {
        self.screen["save"].as_str().unwrap()
    }

    fn can(&self, command: &str) -> bool {
        self.screen["commands"]
            .as_array()
            .unwrap()
            .contains(&json!(command))
    }

    fn menu(&self, part: &str) -> Vec<(Value, Value)> {
        self.screen["menu"][part]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| (entry["name"].clone(), entry["changed"].clone()))
            .collect()
    }
}

fn started_timer(effects: &[Value]) -> bool {
    effects.contains(&json!({ "effect": "start_save_timer", "ms": 800 }))
}

fn stopped_timer(effects: &[Value]) -> bool {
    effects.contains(&json!({ "effect": "stop_save_timer" }))
}

// Opening.

#[test]
fn loading_is_shown_and_changes_are_ignored_until_the_views_arrive() {
    let mut page = Page::new(false);
    page.event(json!({ "event": "started", "remembered": null }));
    let load = page.only_request("load_views");
    assert_eq!(page.screen["state"], "loading");
    assert_eq!(page.screen["commands"], json!([]));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    page.nothing_sent();
    assert!(page.effects().is_empty());

    page.answer(&load, 503, Value::Null);
    assert_eq!(page.screen["state"], "failed");
    page.named("retry_save");
    let load = page.only_request("load_views");
    assert_eq!(page.screen["state"], "loading");
    page.answer(&load, 200, json!({ "shared": "nonsense" }));
    assert_eq!(page.screen["state"], "failed");

    // Started again asks again, for the view remembered by then.
    page.event(json!({ "event": "started", "remembered": id(CLOSED) }));
    let load = page.only_request("load_views");
    page.answer(&load, 200, answer(vec![]));
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.screen["title"], "Closed orders");
    assert!(page.take_reload());

    // The views are loaded once.
    page.event(json!({ "event": "started", "remembered": null }));
    page.nothing_sent();
}

#[test]
fn the_remembered_view_opens_else_the_default_else_all_items() {
    let mut with_default = answer(vec![(own(), 3)]);
    with_default["default_view"] = json!(id(CLOSED));
    let opened = |answer: &Value, remembered| {
        let mut page = Page::open_with(false, answer.clone(), remembered);
        page.nothing_sent();
        let remember = page.effects();
        (page.screen["title"].clone(), remember)
    };
    let remember = |view: Option<u128>| vec![json!({ "effect": "remember", "view": view.map(id) })];
    assert_eq!(
        opened(&with_default, Some(MINE)),
        (json!("Mine"), remember(Some(MINE)))
    );
    // A view opened only because it is the default is not remembered: the next default opens too.
    assert_eq!(
        opened(&with_default, Some(GONE)),
        (json!("Closed orders"), remember(None))
    );
    assert_eq!(
        opened(&with_default, None),
        (json!("Closed orders"), remember(None))
    );
    assert_eq!(
        opened(&answer(vec![]), Some(GONE)),
        (json!("All items"), remember(None))
    );
}

#[test]
fn opening_a_view_saves_nothing() {
    let dead = with(
        copy(),
        json!({
            "filters": [{ "column": id(GONE), "condition": { "op": "is", "value": true } }],
            "sort": [{ "column": id(GONE), "descending": true }]
        }),
    );
    let mut page = Page::open(false, vec![(dead, 4), (own(), 3)], Some(OPEN));
    assert_eq!(page.screen["dropped"], 2);
    assert_eq!(page.screen["current"]["filters"], json!([]));
    for view in [Some(MINE), Some(CLOSED), None, Some(OPEN)] {
        page.show(view);
        assert_eq!(page.save(), "saved");
    }
    assert_eq!(page.screen["dropped"], 2);
    page.named("save_timer");
    page.named("leaving");
    page.nothing_sent();
    assert!(!started_timer(&page.effects()));
}

#[test]
fn shared_view_opens_the_copy() {
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    let check = |page: &Page| {
        assert_eq!(page.screen["current"]["id"], json!(id(COPY)));
        assert_eq!(page.screen["current"]["page_size"], 25);
        assert_eq!(page.screen["title"], "Open orders");
        assert_eq!(page.screen["changed"], true);
        assert_eq!(page.screen["note"], Value::Null);
    };
    check(&page);
    assert_eq!(
        page.effects(),
        vec![json!({ "effect": "remember", "view": id(OPEN) })]
    );
    page.show(None);
    assert_eq!(page.screen["changed"], false);
    assert_eq!(
        page.effects(),
        vec![json!({ "effect": "remember", "view": null })]
    );
    page.take_reload();
    page.show(Some(OPEN));
    check(&page);
    assert!(page.take_reload());
    assert_eq!(
        page.menu("shared"),
        vec![
            (json!("All items"), json!(false)),
            (json!("Open orders"), json!(true)),
            (json!("Closed orders"), json!(false)),
        ]
    );
    // The copy is not listed apart from its shared view, and a view that isn't there opens nothing.
    assert!(page.menu("own").is_empty());
    page.show(Some(GONE));
    check(&page);
}

// The first change, and the saves that follow.

#[test]
fn first_change_makes_a_copy() {
    for (shown, parent, base) in [
        (
            Some(OPEN),
            json!(id(OPEN)),
            fingerprint(&view(OPEN, "Open orders")),
        ),
        (
            None,
            Value::Null,
            fields_fingerprint(&serde_json::from_value::<ResolvedType>(resolved()).unwrap()),
        ),
    ] {
        let mut page = Page::open(false, vec![], shown);
        page.effects();
        page.width(SUPPLIER, 200);
        assert!(started_timer(&page.effects()));
        page.nothing_sent();
        assert_eq!(page.save(), "waiting");
        assert_eq!(page.screen["changed"], true);
        assert_eq!(page.screen["note"], Value::Null);

        page.named("save_timer");
        let save = page.only_request("save_own_view");
        assert_eq!(save.request["id"], json!(id(page.ids)));
        assert_eq!(save.request["version"], Value::Null);
        let sent = &save.request["view"];
        assert_eq!(sent["auto"], true);
        assert_eq!(sent["parent"], parent);
        assert_eq!(sent["base"], json!(base));
        assert_eq!(sent["columns"][0]["width"], 200);
        assert_eq!(page.save(), "saving");

        // The server picks the identifier and the name; the title stays the shared view's.
        let title = page.screen["title"].clone();
        let stored = with(
            sent.clone(),
            json!({ "id": id(COPY), "name": "Renamed (mine)" }),
        );
        page.answer(&save, 200, json!({ "view": stored, "version": 1 }));
        page.nothing_sent();
        assert_eq!(page.save(), "saved");
        assert_eq!(page.screen["current"]["id"], json!(id(COPY)));
        assert_eq!(page.screen["title"], title);

        // Later changes update that copy, still with its base.
        page.width(SUPPLIER, 220);
        page.named("save_timer");
        let save = page.only_request("save_own_view");
        assert_eq!(save.request["id"], json!(id(COPY)));
        assert_eq!(save.request["version"], 1);
        assert_eq!(save.request["view"]["name"], "Renamed (mine)");
        assert_eq!(save.request["view"]["base"], json!(base));
    }
}

#[test]
fn a_manager_gets_a_copy_too() {
    let mut page = Page::open(true, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["auto"], true);
    assert_eq!(save.request["view"]["parent"], json!(id(OPEN)));
}

#[test]
fn an_event_that_changes_nothing_makes_no_copy() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.effects();
    page.page_size(50);
    page.named("clear_all");
    page.width(GONE, 200);
    page.named("keep_mine");
    page.named("reset_view");
    page.event(json!({ "event": "set_filter", "column": id(STATUS), "condition": null }));
    assert!(page.effects().is_empty());
    assert_eq!(page.screen["changed"], false);
    page.nothing_sent();
}

#[test]
fn the_timer_restarts_with_each_change() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    for px in [200, 210, 220] {
        page.effects();
        page.width(SUPPLIER, px);
        assert!(started_timer(&page.effects()));
    }
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["columns"][0]["width"], 220);
    assert_eq!(save.request["version"], 3);
    assert!(save.request["view"].get("auto").is_none());
    assert!(!save.keepalive);
    // A change taken back before the timer needs no save.
    page.stored(&save, MINE, 4);
    page.width(SUPPLIER, 300);
    page.width(SUPPLIER, 220);
    page.named("save_timer");
    page.nothing_sent();
    assert_eq!(page.save(), "saved");
}

#[test]
fn changes_during_a_save_go_together() {
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let first = page.only_request("save_own_view");
    page.width(SUPPLIER, 210);
    page.width(STATUS, 100);
    page.page_size(200);
    page.named("save_timer");
    page.nothing_sent();
    assert_eq!(page.save(), "saving");

    page.stored(&first, COPY, 5);
    let second = page.only_request("save_own_view");
    assert_eq!(second.request["version"], 5);
    assert_eq!(second.request["view"]["page_size"], 200);
    assert_eq!(second.request["view"]["columns"][0]["width"], 210);
    page.stored(&second, COPY, 6);
    page.nothing_sent();
    assert_eq!(page.save(), "saved");
    assert_eq!(page.screen["current"]["page_size"], 200);
}

#[test]
fn copy_exists_is_adopted() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let first = page.only_request("save_own_view");
    page.answer(
        &first,
        409,
        json!({ "error": "copy_exists", "view": copy(), "version": 9 }),
    );
    let second = page.only_request("save_own_view");
    assert_eq!(second.request["id"], json!(id(COPY)));
    assert_eq!(second.request["version"], 9);
    let sent = &second.request["view"];
    assert_eq!(sent["id"], json!(id(COPY)));
    assert_eq!(sent["name"], "Open orders (mine)");
    assert_eq!(sent["page_size"], 50);
    assert_eq!(sent["columns"][0]["width"], 200);
}

#[test]
fn stale_version_sends_again() {
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    page.page_size(100);
    page.named("save_timer");
    let first = page.only_request("save_own_view");
    // Taken back while the save was out: the last change still wins over the other tab's.
    page.page_size(25);
    page.answer(
        &first,
        409,
        json!({ "error": "view_changed", "version": 8 }),
    );
    let second = page.only_request("save_own_view");
    assert_eq!(second.request["version"], 8);
    assert_eq!(second.request["id"], json!(id(COPY)));
    assert_eq!(second.request["view"]["page_size"], 25);

    // Deleted in another tab: the next save makes a new copy.
    page.answer(&second, 404, json!({ "error": "not_found" }));
    let third = page.only_request("save_own_view");
    assert_eq!(third.request["version"], Value::Null);
    assert_eq!(third.request["id"], json!(id(page.ids)));
    assert_eq!(third.request["view"]["auto"], true);
    assert_eq!(third.request["view"]["parent"], json!(id(OPEN)));
    // A create that isn't found is a failure, not a reason to create again.
    page.answer(&third, 404, json!({ "error": "not_found" }));
    page.nothing_sent();
    assert_eq!(page.save(), "failed");
}

#[test]
fn a_deleted_view_of_ones_own_is_made_again() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let first = page.only_request("save_own_view");
    page.effects();
    page.answer(&first, 404, json!({ "error": "not_found" }));
    let second = page.only_request("save_own_view");
    assert_eq!(second.request["version"], Value::Null);
    assert!(second.request["view"].get("auto").is_none());
    page.stored(&second, 201, 1);
    assert_eq!(page.screen["title"], "Mine");
    assert_eq!(page.screen["current"]["id"], json!(id(201)));
    assert!(
        page.effects()
            .contains(&json!({ "effect": "remember", "view": id(201) }))
    );
    assert_eq!(page.menu("own"), vec![(json!("Mine"), json!(false))]);
}

#[test]
fn a_change_follows_its_own_view() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.effects();
    page.show(Some(MINE));
    assert!(stopped_timer(&page.effects()));
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["parent"], json!(id(OPEN)));
    assert_eq!(save.request["view"]["auto"], true);
    assert_eq!(page.screen["title"], "Mine");
    assert_eq!(page.screen["current"]["columns"][0]["width"], Value::Null);
    // The whole page is asked about, whichever view the save belongs to.
    assert_eq!(page.save(), "saving");

    let before = page.screen["current"].clone();
    page.take_reload();
    page.stored(&save, COPY, 1);
    assert_eq!(page.screen["current"], before);
    assert!(!page.take_reload());
    page.nothing_sent();

    page.show(Some(OPEN));
    assert_eq!(page.screen["current"]["columns"][0]["width"], 200);
    assert_eq!(page.screen["current"]["id"], json!(id(COPY)));
}

#[test]
fn a_failure_in_another_view_still_shows() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.show(Some(MINE));
    let save = page.only_request("save_own_view");
    page.answer(&save, 503, Value::Null);
    assert_eq!(page.save(), "failed");
    page.named("retry_save");
    let again = page.only_request("save_own_view");
    assert_eq!(again.request["view"]["parent"], json!(id(OPEN)));
    assert_eq!(again.request["view"]["columns"][0]["width"], 200);
}

#[test]
fn a_dead_filter_does_not_block_saving() {
    let dead = with(
        own(),
        json!({ "filters": [
            { "column": id(GONE), "condition": { "op": "is", "value": true } },
            { "column": id(SUPPLIER), "condition": { "op": "contains", "text": "Acme" } }
        ] }),
    );
    let mut page = Page::open(false, vec![(dead, 3)], Some(MINE));
    assert_eq!(page.screen["dropped"], 1);
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(
        save.request["view"]["filters"],
        json!([{ "column": id(SUPPLIER), "condition": { "op": "contains", "text": "Acme" } }])
    );
    page.stored(&save, MINE, 4);
    // The stored view no longer has the dead filter.
    assert_eq!(page.screen["dropped"], 0);
}

#[test]
fn leaving_sends_the_waiting_save() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.effects();
    page.named("leaving");
    let save = page.only_request("save_own_view");
    assert!(save.keepalive);
    assert!(stopped_timer(&page.effects()));
    // Nothing more while that first save is out, so the page must ask before it closes.
    page.width(SUPPLIER, 210);
    page.named("leaving");
    page.nothing_sent();
    assert_eq!(page.screen["cannot_finish"], true);
    page.stored(&save, COPY, 1);
    let second = page.only_request("save_own_view");
    assert!(!second.keepalive);
    page.stored(&second, COPY, 2);
    assert_eq!(page.screen["cannot_finish"], false);
    page.named("leaving");
    page.nothing_sent();
}

#[test]
fn cannot_finish_counts_the_bytes_of_the_body() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.width(SUPPLIER, 200);
    assert_eq!(page.screen["cannot_finish"], false);
    let filter = |count: usize, last: usize| {
        let mut values = vec!["é".repeat(300); count];
        values.push("x".repeat(last));
        json!({
            "event": "set_filter", "column": id(STATUS),
            "condition": { "op": "any_of", "values": values }
        })
    };
    // The body at the limit, worked out from a smaller one.
    page.event(filter(98, 1));
    let body = json!({ "view": page.screen["current"], "version": 3 });
    let room = 60_000 - body.to_string().len();
    page.event(filter(98, 1 + room));
    let body = json!({ "view": page.screen["current"], "version": 3 });
    assert_eq!(body.to_string().len(), 60_000);
    assert_eq!(page.screen["cannot_finish"], false);
    page.event(filter(98, 2 + room));
    assert_eq!(page.screen["cannot_finish"], true);
    assert_eq!(page.save(), "waiting");
}

#[test]
fn a_failed_save_waits_for_retry() {
    for status in [0, 401, 403, 503] {
        let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
        page.width(SUPPLIER, 200);
        page.named("save_timer");
        let first = page.only_request("save_own_view");
        page.effects();
        page.answer(&first, status, Value::Null);
        assert_eq!(page.save(), "failed", "{status}");
        page.width(SUPPLIER, 230);
        page.page_size(100);
        assert!(!started_timer(&page.effects()));
        page.named("save_timer");
        page.named("leaving");
        page.nothing_sent();
        assert_eq!(page.save(), "failed");
        assert_eq!(page.screen["cannot_finish"], true);
        assert_eq!(page.screen["current"]["page_size"], 100);

        page.named("retry_save");
        assert_eq!(page.save(), "saving");
        let second = page.only_request("save_own_view");
        assert_eq!(second.request["version"], 4);
        assert_eq!(second.request["view"]["page_size"], 100);
        assert_eq!(second.request["view"]["columns"][0]["width"], 230);
        page.stored(&second, COPY, 5);
        assert_eq!(page.save(), "saved");
        page.named("retry_save");
        page.nothing_sent();
    }
}

#[test]
fn a_refused_save_gives_the_reason() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.effects();
    page.answer(
        &save,
        422,
        json!({ "error": "invalid_view", "column": id(SUPPLIER) }),
    );
    assert_eq!(page.save(), "failed");
    assert_eq!(
        page.said(),
        ["The view’s setting for Supplier can’t be used. Change or remove it and try again."]
    );
    page.nothing_sent();
}

#[test]
fn a_taken_name_goes_back_and_the_rest_is_saved() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.event(json!({
        "event": "edit_view", "name": " Yours ", "chips": null, "kanban": null,
        "columns": [id(STATUS)]
    }));
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["name"], "Yours");
    page.effects();
    page.answer(&save, 409, json!({ "error": "name_taken" }));
    assert_eq!(
        page.said(),
        ["You already have a view with that name. Choose a different name."]
    );
    assert_eq!(page.screen["title"], "Mine");
    let again = page.only_request("save_own_view");
    assert_eq!(again.request["view"]["name"], "Mine");
    assert_eq!(
        again.request["view"]["columns"],
        json!([column(STATUS), column(PRODUCT)])
    );
    // Refused under its stored name too, which the server never does: the views are read once, and
    // nothing is sent over and over.
    page.answer(&again, 409, json!({ "error": "name_taken" }));
    let find = page.only_request("load_views");
    page.answer(&find, 200, answer(vec![(own(), 3)]));
    page.nothing_sent();
    assert_eq!(page.save(), "failed");
}

#[test]
fn an_event_without_an_identifier_keeps_the_change() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.raw(&json!({ "event": "set_width", "column": id(SUPPLIER), "px": 200 }));
    page.raw(&json!({ "event": "save_timer" }));
    page.nothing_sent();
    assert_eq!(page.save(), "waiting");
    page.show(Some(CLOSED));
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["id"], json!(id(page.ids)));
    assert_eq!(save.request["view"]["parent"], json!(id(OPEN)));
    // An update needs no identifier.
    page.stored(&save, COPY, 1);
    page.show(Some(OPEN));
    page.raw(&json!({ "event": "set_width", "column": id(SUPPLIER), "px": 210 }));
    page.raw(&json!({ "event": "save_timer" }));
    page.only_request("save_own_view");
}

// What each change does.

#[test]
fn sort_cycles_down_up_off() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    let sort = |page: &mut Page, column: u128| {
        page.event(json!({ "event": "cycle_sort", "column": id(column) }));
    };
    let key =
        |column: u128, descending: bool| json!({ "column": id(column), "descending": descending });
    sort(&mut page, AMOUNT);
    sort(&mut page, SUPPLIER);
    assert_eq!(
        page.screen["current"]["sort"],
        json!([key(AMOUNT, true), key(SUPPLIER, true)])
    );
    sort(&mut page, AMOUNT);
    assert_eq!(
        page.screen["current"]["sort"],
        json!([key(AMOUNT, false), key(SUPPLIER, true)])
    );
    sort(&mut page, AMOUNT);
    assert_eq!(page.screen["current"]["sort"], json!([key(SUPPLIER, true)]));

    for column in [STATUS, AMOUNT, EXTRA, EXTRA + 1] {
        sort(&mut page, column);
    }
    let five = page.screen["current"]["sort"].clone();
    assert_eq!(five.as_array().unwrap().len(), 5);
    page.effects();
    sort(&mut page, EXTRA + 2);
    assert_eq!(page.said(), ["A view can sort by at most 5 columns."]);
    assert_eq!(page.screen["current"]["sort"], five);
    // A field of a group can't be sorted.
    page.named("clear_all");
    page.effects();
    sort(&mut page, PRODUCT);
    assert_eq!(page.said().len(), 1);
    assert_eq!(page.screen["current"]["sort"], json!([]));
}

#[test]
fn filters_are_set_replaced_and_removed() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    let set = |page: &mut Page, column: u128, condition: Value| {
        page.event(json!({ "event": "set_filter", "column": id(column), "condition": condition }));
    };
    let acme = json!({ "op": "contains", "text": "Acme" });
    set(
        &mut page,
        SUPPLIER,
        json!({ "op": "contains", "text": "A" }),
    );
    set(
        &mut page,
        STATUS,
        json!({ "op": "any_of", "values": ["Open"] }),
    );
    set(&mut page, SUPPLIER, acme.clone());
    let filters = page.screen["current"]["filters"].clone();
    assert_eq!(
        filters[0],
        json!({ "column": id(SUPPLIER), "condition": acme })
    );
    assert_eq!(filters.as_array().unwrap().len(), 2);
    // A condition that doesn't suit the column would make every later save fail.
    page.effects();
    set(&mut page, AMOUNT, json!({ "op": "is", "value": true }));
    assert_eq!(page.said(), ["That setting can’t be used in this view."]);
    assert_eq!(page.screen["current"]["filters"], filters);
    set(&mut page, STATUS, Value::Null);
    assert_eq!(
        page.screen["current"]["filters"].as_array().unwrap().len(),
        1
    );
    page.event(json!({ "event": "cycle_sort", "column": id(AMOUNT) }));
    page.named("clear_all");
    assert_eq!(page.screen["current"]["filters"], json!([]));
    assert_eq!(page.screen["current"]["sort"], json!([]));
}

#[test]
fn widths_stay_within_the_limits() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    for (px, stored) in [
        (json!(10), 60),
        (json!(5000), 800),
        (json!(120.6), 121),
        (json!(-5), 60),
    ] {
        page.event(json!({ "event": "set_width", "column": id(SUPPLIER), "px": px }));
        assert_eq!(page.screen["current"]["columns"][0]["width"], stored);
    }
}

#[test]
fn pins_are_kept_in_order_up_to_fifty() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    let pin = |page: &mut Page, row: u128| {
        page.event(json!({ "event": "toggle_pin", "row": id(row) }));
    };
    for row in 1000..1050 {
        pin(&mut page, row);
    }
    page.effects();
    pin(&mut page, 1050);
    assert_eq!(page.said(), ["A view can pin at most 50 items."]);
    pin(&mut page, 1000);
    let pinned = page.screen["current"]["pinned"].clone();
    assert_eq!(pinned.as_array().unwrap().len(), 49);
    assert_eq!(pinned[0], json!(id(1001)));
}

#[test]
fn kanban_takes_the_first_choice_field() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.event(json!({ "event": "set_mode", "mode": "kanban" }));
    assert_eq!(page.screen["current"]["mode"], "kanban");
    assert_eq!(
        page.screen["current"]["kanban"],
        json!({ "column": id(STATUS), "order": [] })
    );
    page.event(json!({ "event": "set_mode", "mode": "chips" }));
    assert_eq!(page.screen["current"]["mode"], "chips");
}

#[test]
fn editing_keeps_unlisted_columns() {
    let wide = with(
        own(),
        json!({ "columns": [
            { "column": id(SUPPLIER), "width": 180 }, column(PRODUCT), column(STATUS),
            column(SECRET), column(AMOUNT)
        ] }),
    );
    let mut page = Page::open(false, vec![(wide, 3)], Some(MINE));
    page.event(json!({
        "event": "edit_view", "name": "Ours", "columns": [id(AMOUNT), id(SUPPLIER), id(EXTRA)],
        "chips": { "label": id(SUPPLIER), "colour": null },
        "kanban": { "column": id(STATUS), "order": ["Closed"] }
    }));
    let current = &page.screen["current"];
    assert_eq!(
        current["columns"],
        json!([
            column(AMOUNT),
            column(PRODUCT),
            { "column": id(SUPPLIER), "width": 180 },
            column(SECRET),
            column(EXTRA)
        ])
    );
    assert_eq!(current["name"], "Ours");
    assert_eq!(current["chips"]["label"], json!(id(SUPPLIER)));
    assert_eq!(current["kanban"]["order"], json!(["Closed"]));

    // Null leaves the chip and lane settings as they are, and a bad name changes nothing.
    page.event(json!({
        "event": "edit_view", "name": "Ours", "columns": [], "chips": null, "kanban": null
    }));
    let current = page.screen["current"].clone();
    assert_eq!(current["columns"], json!([column(PRODUCT), column(SECRET)]));
    assert_eq!(current["kanban"]["order"], json!(["Closed"]));
    page.effects();
    page.event(json!({
        "event": "edit_view", "name": "a/b", "columns": [id(STATUS)], "chips": null, "kanban": null
    }));
    assert_eq!(page.said().len(), 1);
    assert_eq!(page.screen["current"], current);
}

#[test]
fn editing_a_shared_view_does_not_rename_it() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    assert!(!page.can("rename"));
    page.event(json!({
        "event": "edit_view", "name": "Other", "columns": [id(STATUS)], "chips": null,
        "kanban": null
    }));
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["name"], "Open orders");
    assert_eq!(page.screen["title"], "Open orders");
}

#[test]
fn only_changes_to_the_rows_ask_for_a_reload() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.take_reload();
    page.width(SUPPLIER, 200);
    page.event(json!({
        "event": "edit_view", "name": "Mine", "columns": [id(STATUS)], "chips": null,
        "kanban": null
    }));
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.stored(&save, MINE, 4);
    assert!(!page.take_reload());
    for event in [
        json!({ "event": "page_size" }),
        json!({ "event": "set_page_size", "size": 25 }),
        json!({ "event": "set_filter", "column": id(SUPPLIER), "condition": { "op": "contains", "text": "A" } }),
        json!({ "event": "cycle_sort", "column": id(SUPPLIER) }),
        json!({ "event": "clear_all" }),
        json!({ "event": "toggle_pin", "row": id(1000) }),
        json!({ "event": "set_mode", "mode": "chips" }),
        json!({ "event": "reset_view" }),
        json!({ "event": "open_view", "id": null }),
    ] {
        let known = event["event"] != "page_size";
        page.event(event.clone());
        assert_eq!(page.take_reload(), known, "{event}");
        assert!(!page.take_reload());
    }
}

// The note, and going back to the shared view.

#[test]
fn the_note_comes_and_goes() {
    let stale = with(copy(), json!({ "base": "0".repeat(32) }));
    let mut page = Page::open(false, vec![(stale, 4), (own(), 3)], Some(OPEN));
    assert_eq!(page.screen["note"], "shared_changed");
    page.nothing_sent();

    page.named("keep_mine");
    assert_eq!(page.screen["note"], Value::Null);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(
        save.request["view"]["base"],
        json!(fingerprint(&view(OPEN, "Open orders")))
    );
    assert_eq!(save.request["view"]["page_size"], 25);
    page.stored(&save, COPY, 5);

    page.take_reload();
    page.named("reset_view");
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(COPY)));
    assert_eq!(page.screen["changed"], true);
    page.effects();
    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.screen["current"], view(OPEN, "Open orders"));
    assert!(page.take_reload());
    assert_eq!(page.said(), ["Your changes to this view were removed."]);

    // A view made on purpose never shows the note; its reset keeps the view.
    page.show(Some(MINE));
    assert_eq!(page.screen["note"], Value::Null);
    page.named("reset_view");
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    assert_eq!(
        save.request["view"],
        with(view(MINE, "Mine"), json!({ "parent": id(OPEN) }))
    );
    assert_eq!(save.request["version"], 3);
}

#[test]
fn a_copy_of_all_items_notes_changed_fields() {
    let all = with(
        view(COPY, "All items"),
        json!({ "auto": true, "base": "0".repeat(32) }),
    );
    let mut page = Page::open(true, vec![(all, 4)], None);
    assert_eq!(page.screen["note"], "fields_changed");
    assert_eq!(page.screen["changed"], true);
    // There is no shared view to update.
    assert!(!page.can("publish"));
    assert!(!page.can("delete_view"));
    page.named("reset_view");
    let delete = page.only_request("delete_own_view");
    page.answer(&delete, 204, Value::Null);
    // Back to every visible field in type order.
    assert_eq!(
        page.screen["current"]["columns"].as_array().unwrap().len(),
        7
    );
    assert_eq!(page.screen["note"], Value::Null);
}

#[test]
fn a_copy_never_stored_is_reset_without_a_request() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.effects();
    page.named("reset_view");
    page.nothing_sent();
    assert!(stopped_timer(&page.effects()));
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.save(), "saved");
    page.named("save_timer");
    page.nothing_sent();
}

#[test]
fn a_reset_waits_for_the_save_that_is_out() {
    // The first save is out: its answer names the copy, which is then deleted and stays away.
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.width(SUPPLIER, 210);
    page.named("reset_view");
    page.nothing_sent();
    page.stored(&save, COPY, 1);
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(COPY)));
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.save(), "saved");

    // Another tab's copy is the one to delete.
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.named("reset_view");
    page.answer(
        &save,
        409,
        json!({ "error": "copy_exists", "view": copy(), "version": 2 }),
    );
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(COPY)));
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();

    // The save found its copy gone: there is nothing to delete, and nothing to make again.
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.named("reset_view");
    page.answer(&save, 404, json!({ "error": "not_found" }));
    page.nothing_sent();
    assert_eq!(page.screen["changed"], false);
}

#[test]
fn a_failed_reset_keeps_the_copy_and_its_changes() {
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("reset_view");
    let delete = page.only_request("delete_own_view");
    page.effects();
    page.answer(&delete, 0, Value::Null);
    assert_eq!(page.said(), ["The server could not be reached. Try again."]);
    assert_eq!(page.screen["changed"], true);
    // The change that was waiting is saved after all.
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["columns"][0]["width"], 200);
    assert_eq!(save.request["version"], 4);
}

// Sharing.

#[test]
fn publish_then_delete_the_copy() {
    let mut page = Page::open(true, vec![(copy(), 4)], Some(OPEN));
    page.event(json!({ "event": "publish", "name": " Open orders 2 " }));
    let publish = page.only_request("save_shared_view");
    assert_eq!(publish.request["id"], json!(id(OPEN)));
    assert_eq!(publish.request["views_version"], 7);
    assert_eq!(
        publish.request["base"],
        json!(fingerprint(&view(OPEN, "Open orders")))
    );
    let published = with(view(OPEN, "Open orders 2"), json!({ "page_size": 25 }));
    assert_eq!(publish.request["view"], published);
    assert_eq!(page.save(), "saving");
    assert_eq!(page.screen["cannot_finish"], true);

    page.take_reload();
    page.answer(
        &publish,
        200,
        json!({ "view": published, "views_version": 8 }),
    );
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(COPY)));
    page.effects();
    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.said(), ["The view was updated for everyone."]);
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.screen["current"], published);
    assert_eq!(
        page.menu("shared")[1],
        (json!("Open orders 2"), json!(false))
    );
    // The same rows are on screen, so nothing is read again.
    assert!(!page.take_reload());
    page.nothing_sent();

    // The new version is the one used from here on.
    page.named("make_default");
    let default = page.only_request("set_default_view");
    assert_eq!(default.request["views_version"], 8);
    assert_eq!(default.request["view"], json!(id(OPEN)));
}

#[test]
fn a_failed_delete_after_publishing_keeps_the_copy() {
    let mut page = Page::open(true, vec![(copy(), 4)], Some(OPEN));
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    page.answer(
        &publish,
        200,
        json!({ "view": publish.request["view"], "views_version": 8 }),
    );
    let delete = page.only_request("delete_own_view");
    page.effects();
    page.answer(&delete, 503, Value::Null);
    assert_eq!(
        page.said(),
        ["The view was updated for everyone, but your own copy of it could not be removed."]
    );
    assert_eq!(page.screen["changed"], true);
    assert_eq!(page.screen["current"]["id"], json!(id(COPY)));
    // The copy now rests on what was published, so the note doesn't warn about it.
    assert_eq!(page.screen["note"], Value::Null);
    let save = page.only_request("save_own_view");
    assert_eq!(
        save.request["view"]["base"],
        json!(fingerprint(&publish.request["view"]))
    );
}

#[test]
fn publishing_over_a_changed_view_asks() {
    let mut page = Page::open(true, vec![(copy(), 4)], Some(OPEN));
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    page.effects();
    let newer = with(view(OPEN, "Open orders"), json!({ "page_size": 200 }));
    page.answer(
        &publish,
        409,
        json!({
            "error": "shared_view_changed", "shared": [newer], "default_view": id(OPEN),
            "views_version": 12
        }),
    );
    page.nothing_sent();
    assert_eq!(
        page.effects(),
        vec![json!({ "effect": "ask", "question": "publish_over" })]
    );
    assert_eq!(page.screen["note"], "shared_changed");
    assert_eq!(page.screen["current"]["page_size"], 25);
    assert_eq!(page.menu("shared").len(), 2);

    page.event(json!({ "event": "publish_anyway", "name": "Open orders" }));
    let again = page.only_request("save_shared_view");
    assert_eq!(again.request["base"], json!(fingerprint(&newer)));
    assert_eq!(again.request["views_version"], 12);
}

#[test]
fn a_copy_without_a_base_asks_before_publishing() {
    let mut unmarked = copy();
    unmarked.as_object_mut().unwrap().remove("base");
    let mut page = Page::open(true, vec![(unmarked, 4)], Some(OPEN));
    assert_eq!(page.screen["note"], "shared_changed");
    page.effects();
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    page.nothing_sent();
    assert_eq!(
        page.effects(),
        vec![json!({ "effect": "ask", "question": "publish_over" })]
    );
    page.event(json!({ "event": "publish_anyway", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    assert_eq!(
        publish.request["base"],
        json!(fingerprint(&view(OPEN, "Open orders")))
    );
}

#[test]
fn publishing_at_once_sends_the_present_settings() {
    // The save is still waiting: it is dropped, and no copy was ever stored.
    let mut page = Page::open(true, vec![], Some(OPEN));
    page.page_size(100);
    page.effects();
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    assert!(stopped_timer(&page.effects()));
    let publish = page.only_request("save_shared_view");
    assert_eq!(publish.request["view"]["page_size"], 100);
    page.named("save_timer");
    page.named("leaving");
    page.nothing_sent();
    page.answer(
        &publish,
        200,
        json!({ "view": publish.request["view"], "views_version": 8 }),
    );
    page.nothing_sent();
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.screen["current"]["page_size"], 100);
    assert_eq!(page.save(), "saved");
}

#[test]
fn publishing_with_a_save_out_deletes_the_copy_it_made() {
    let mut page = Page::open(true, vec![], Some(OPEN));
    page.page_size(100);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.page_size(200);
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    assert_eq!(publish.request["view"]["page_size"], 200);
    page.answer(
        &publish,
        200,
        json!({ "view": publish.request["view"], "views_version": 8 }),
    );
    page.nothing_sent();
    page.stored(&save, COPY, 1);
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(COPY)));
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.screen["current"]["page_size"], 200);
}

#[test]
fn a_change_made_while_publishing_is_kept() {
    let mut page = Page::open(true, vec![(copy(), 4)], Some(OPEN));
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    page.page_size(200);
    page.answer(
        &publish,
        200,
        json!({ "view": publish.request["view"], "views_version": 8 }),
    );
    // The copy differs from what was published, so it stays and is saved.
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["page_size"], 200);
    assert_eq!(
        save.request["view"]["base"],
        json!(fingerprint(&publish.request["view"]))
    );
    page.stored(&save, COPY, 5);

    // The same during the delete: the change becomes a new copy.
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    page.answer(
        &publish,
        200,
        json!({ "view": publish.request["view"], "views_version": 9 }),
    );
    let delete = page.only_request("delete_own_view");
    page.page_size(25);
    page.answer(&delete, 204, Value::Null);
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["version"], Value::Null);
    assert_eq!(save.request["view"]["page_size"], 25);
    assert_eq!(page.screen["changed"], true);
}

#[test]
fn publishing_a_deleted_view_keeps_the_copy_as_ones_own() {
    let mut page = Page::open(true, vec![(copy(), 4)], Some(OPEN));
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    page.effects();
    page.answer(
        &publish,
        409,
        json!({
            "error": "shared_view_changed", "shared": [view(CLOSED, "Closed orders")],
            "default_view": null, "views_version": 9
        }),
    );
    page.nothing_sent();
    let effects = page.effects();
    assert!(effects.contains(&json!({ "effect": "remember", "view": id(COPY) })));
    assert!(!effects.iter().any(|effect| effect["effect"] == "ask"));
    assert_eq!(page.screen["title"], "Open orders (mine)");
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.screen["note"], Value::Null);
    assert_eq!(
        page.menu("own"),
        vec![(json!("Open orders (mine)"), json!(false))]
    );
}

#[test]
fn a_copy_whose_shared_view_is_gone_becomes_ones_own() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.effects();
    let mut ordinary = with(
        save.request["view"].clone(),
        json!({ "id": id(COPY), "parent": null }),
    );
    ordinary.as_object_mut().unwrap().remove("auto");
    ordinary.as_object_mut().unwrap().remove("base");
    page.answer(&save, 200, json!({ "view": ordinary, "version": 1 }));
    page.nothing_sent();
    assert_eq!(page.screen["current"], ordinary);
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.menu("shared").len(), 2);
    assert_eq!(page.menu("own").len(), 1);
    assert!(
        page.effects()
            .contains(&json!({ "effect": "remember", "view": id(COPY) }))
    );
}

#[test]
fn a_new_view_is_made_then_opened() {
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    page.event(json!({ "event": "new_view", "name": " Late " }));
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["version"], Value::Null);
    assert_eq!(save.request["id"], json!(id(page.ids)));
    let sent = &save.request["view"];
    assert_eq!(sent["name"], "Late");
    assert_eq!(sent["parent"], json!(id(OPEN)));
    assert_eq!(sent["page_size"], 25);
    assert!(sent.get("auto").is_none());
    assert!(sent.get("base").is_none());
    assert_eq!(page.screen["title"], "Open orders");
    page.effects();
    page.stored(&save, 201, 1);
    assert_eq!(page.screen["title"], "Late");
    assert!(page.can("rename"));
    assert!(
        page.effects()
            .contains(&json!({ "effect": "remember", "view": id(201) }))
    );
    page.nothing_sent();

    // A taken name is told, and nothing else changes.
    page.event(json!({ "event": "new_view", "name": "Late" }));
    let save = page.only_request("save_own_view");
    page.effects();
    page.answer(&save, 409, json!({ "error": "name_taken" }));
    assert_eq!(
        page.said(),
        ["You already have a view with that name. Choose a different name."]
    );
    assert_eq!(page.menu("own").len(), 1);
    assert_eq!(page.save(), "saved");

    // So is a name no view can have, without asking the server.
    page.event(json!({ "event": "new_view", "name": "  " }));
    page.nothing_sent();
    assert_eq!(page.said().len(), 1);
}

#[test]
fn a_new_view_waits_for_an_identifier() {
    let mut page = Page::open(false, vec![], Some(OPEN));
    page.raw(&json!({ "event": "new_view", "name": "Late" }));
    page.nothing_sent();
    page.effects();
    // One thing at a time.
    page.event(json!({ "event": "new_view", "name": "Later" }));
    assert_eq!(
        page.said(),
        ["Wait until the last change is finished, then try again."]
    );
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["view"]["name"], "Late");
}

#[test]
fn sharing_a_view_opens_it() {
    let mut page = Page::open(true, vec![(own(), 3)], Some(MINE));
    page.event(json!({ "event": "save_as_shared", "name": "Everyone" }));
    let save = page.only_request("save_shared_view");
    let new = id(page.ids);
    assert_eq!(save.request["id"], json!(new));
    assert_eq!(save.request["base"], Value::Null);
    assert_eq!(save.request["views_version"], 7);
    assert_eq!(save.request["view"]["parent"], Value::Null);
    page.effects();
    page.answer(
        &save,
        200,
        json!({ "view": save.request["view"], "views_version": 8 }),
    );
    assert_eq!(page.screen["title"], "Everyone");
    assert_eq!(page.menu("shared").len(), 4);
    assert_eq!(page.menu("own").len(), 1);
    assert!(
        page.effects()
            .contains(&json!({ "effect": "remember", "view": new }))
    );

    page.named("make_default");
    let default = page.only_request("set_default_view");
    assert_eq!(default.request["view"], json!(new));
    page.answer(&default, 200, json!({ "views_version": 9 }));
    assert!(!page.can("make_default"));
    assert_eq!(page.screen["menu"]["shared"][3]["default"], true);
    assert_eq!(page.screen["menu"]["shared"][0]["default"], false);

    // Someone else changed the shared views: theirs are shown, and nothing was saved.
    page.show(None);
    page.named("make_default");
    let default = page.only_request("set_default_view");
    assert_eq!(default.request["view"], Value::Null);
    page.effects();
    page.answer(
        &default,
        409,
        json!({
            "error": "views_changed", "shared": [view(CLOSED, "Closed orders")],
            "default_view": id(CLOSED), "views_version": 15
        }),
    );
    assert_eq!(
        page.said(),
        ["Someone else changed the shared views. Check them and try again."]
    );
    assert_eq!(page.menu("shared").len(), 2);
    page.named("make_default");
    let default = page.only_request("set_default_view");
    assert_eq!(default.request["views_version"], 15);
}

#[test]
fn deleting_asks_first() {
    let mut page = Page::open(true, vec![(own(), 3)], Some(MINE));
    page.effects();
    let confirmed = json!({ "event": "confirmed", "question": "delete_view" });
    // An answer to a question nobody asked does nothing.
    page.event(confirmed.clone());
    page.nothing_sent();
    page.named("delete_view");
    page.nothing_sent();
    assert_eq!(
        page.effects(),
        vec![json!({ "effect": "ask", "question": "delete_view" })]
    );
    // Nor does one about a view no longer open.
    page.show(Some(CLOSED));
    page.event(confirmed.clone());
    page.nothing_sent();

    page.show(Some(MINE));
    page.named("delete_view");
    page.event(confirmed.clone());
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(MINE)));
    page.effects();
    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.said(), ["The view was deleted."]);
    assert_eq!(page.screen["title"], "All items");
    assert!(page.menu("own").is_empty());

    page.show(Some(CLOSED));
    page.named("delete_view");
    page.event(confirmed);
    let delete = page.only_request("delete_shared_view");
    assert_eq!(delete.request["id"], json!(id(CLOSED)));
    assert_eq!(delete.request["views_version"], 7);
    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.menu("shared").len(), 2);
    // The delete's answer has no body; it raised the version by one.
    page.show(Some(OPEN));
    page.named("make_default");
    let default = page.only_request("set_default_view");
    assert_eq!(default.request["views_version"], 8);
}

#[test]
fn deleting_waits_for_the_save_that_is_out() {
    let confirmed = json!({ "event": "confirmed", "question": "delete_view" });
    let mut page = Page::open(true, vec![(own(), 3)], Some(MINE));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.width(SUPPLIER, 210);
    page.named("delete_view");
    page.event(confirmed.clone());
    page.nothing_sent();
    page.answer(&save, 409, json!({ "error": "view_changed", "version": 6 }));
    let delete = page.only_request("delete_own_view");
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
    assert!(page.menu("own").is_empty());

    // A shared view's copy outlives it, as an ordinary view.
    page.show(Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.named("delete_view");
    page.event(confirmed);
    page.nothing_sent();
    page.stored(&save, COPY, 1);
    let delete = page.only_request("delete_shared_view");
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
    assert_eq!(page.screen["current"]["id"], json!(id(COPY)));
    assert_eq!(page.screen["current"]["parent"], Value::Null);
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.menu("own").len(), 1);
}

#[test]
fn only_allowed_commands_are_listed_and_followed() {
    let mut page = Page::open(false, vec![(copy(), 4), (own(), 3)], Some(OPEN));
    assert_eq!(page.screen["commands"], json!(["new_view", "reset_view"]));
    page.effects();
    for event in [
        json!({ "event": "publish", "name": "X" }),
        json!({ "event": "publish_anyway", "name": "X" }),
        json!({ "event": "save_as_shared", "name": "X" }),
        json!({ "event": "make_default" }),
        json!({ "event": "delete_view" }),
        json!({ "event": "confirmed", "question": "delete_view" }),
        json!({ "event": "keep_mine" }),
    ] {
        page.event(event);
    }
    page.nothing_sent();
    assert!(page.effects().is_empty());
    page.show(Some(MINE));
    assert_eq!(
        page.screen["commands"],
        json!(["new_view", "rename", "reset_view", "delete_view"])
    );

    let mut manager = Page::open(true, vec![(copy(), 4)], Some(OPEN));
    assert_eq!(
        manager.screen["commands"],
        json!([
            "new_view",
            "reset_view",
            "publish",
            "save_as_shared",
            "make_default",
            "delete_view"
        ])
    );
    manager.show(None);
    assert_eq!(
        manager.screen["commands"],
        json!(["new_view", "save_as_shared"])
    );
}

// Creates whose answer was lost.

/// Changes "Open orders" for the first time; the server's answer to that save is lost.
fn lose_the_first_save(page: &mut Page, status: u16) {
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.answer(&save, status, Value::Null);
    page.nothing_sent();
    assert_eq!(page.save(), "failed");
    page.effects();
}

/// The first save sent again, which tells which copy there is. The server either had stored the
/// first one or stores this one.
fn find_the_copy(page: &mut Page, had_stored: bool) {
    let again = page.only_request("save_own_view");
    assert_eq!(again.request["version"], Value::Null);
    assert_eq!(again.request["view"]["auto"], true);
    assert_eq!(page.save(), "saving");
    if had_stored {
        page.answer(
            &again,
            409,
            json!({ "error": "copy_exists", "view": copy(), "version": 1 }),
        );
    } else {
        page.stored(&again, COPY, 1);
    }
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(COPY)));
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
    assert_eq!(page.screen["changed"], false);
    assert_eq!(page.save(), "saved");
}

#[test]
fn a_reset_removes_a_copy_whose_first_save_went_unanswered() {
    for status in [0, 503] {
        for had_stored in [true, false] {
            let mut page = Page::open(false, vec![], Some(OPEN));
            lose_the_first_save(&mut page, status);
            page.named("reset_view");
            find_the_copy(&mut page, had_stored);
            assert_eq!(page.said(), ["Your changes to this view were removed."]);

            // The same when the answer is lost while the reset waits for it.
            page.width(SUPPLIER, 200);
            page.named("save_timer");
            let save = page.only_request("save_own_view");
            page.named("reset_view");
            page.nothing_sent();
            page.effects();
            page.answer(&save, status, Value::Null);
            find_the_copy(&mut page, had_stored);
            assert_eq!(page.said(), ["Your changes to this view were removed."]);
        }
    }
}

#[test]
fn a_reset_that_cannot_find_the_copy_removes_nothing() {
    for status in [0, 403, 503] {
        let mut page = Page::open(false, vec![], Some(OPEN));
        lose_the_first_save(&mut page, 0);
        page.named("reset_view");
        let again = page.only_request("save_own_view");
        page.answer(&again, status, Value::Null);
        page.nothing_sent();
        assert_eq!(
            page.said(),
            ["Nothing was removed, and your changes are still here. Try again."]
        );
        assert_eq!(page.screen["changed"], true);
        assert_eq!(page.screen["current"]["columns"][0]["width"], 200);
        assert_eq!(page.save(), "failed");
        // Trying again looks again.
        page.named("reset_view");
        find_the_copy(&mut page, true);
    }
}

#[test]
fn publishing_removes_a_copy_whose_first_save_went_unanswered() {
    for during in [false, true] {
        for had_stored in [true, false] {
            let mut page = Page::open(true, vec![], Some(OPEN));
            page.width(SUPPLIER, 200);
            page.named("save_timer");
            let save = page.only_request("save_own_view");
            if !during {
                page.answer(&save, 0, Value::Null);
            }
            page.event(json!({ "event": "publish", "name": "Open orders" }));
            let publish = page.only_request("save_shared_view");
            let published = json!({ "view": publish.request["view"], "views_version": 8 });
            page.answer(&publish, 200, published);
            if during {
                page.nothing_sent();
                page.answer(&save, 0, Value::Null);
            }
            page.effects();
            find_the_copy(&mut page, had_stored);
            assert_eq!(page.said(), ["The view was updated for everyone."]);
            assert_eq!(page.screen["current"]["columns"][0]["width"], 200);
        }
    }
}

#[test]
fn publishing_says_when_the_copy_could_not_be_found() {
    let mut page = Page::open(true, vec![], Some(OPEN));
    lose_the_first_save(&mut page, 0);
    page.event(json!({ "event": "publish", "name": "Open orders" }));
    let publish = page.only_request("save_shared_view");
    let published = json!({ "view": publish.request["view"], "views_version": 8 });
    page.answer(&publish, 200, published);
    let again = page.only_request("save_own_view");
    page.effects();
    page.answer(&again, 503, Value::Null);
    page.nothing_sent();
    assert_eq!(
        page.said(),
        ["The view was updated for everyone, but your own copy of it could not be removed."]
    );
    assert_eq!(page.screen["changed"], true);
    assert_eq!(page.screen["note"], Value::Null);
}

#[test]
fn a_change_during_a_reset_is_refused_aloud() {
    let busy = ["Wait until the last change is finished, then try again."];
    let mut page = Page::open(false, vec![(copy(), 4)], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.named("reset_view");
    page.effects();
    // While it waits for the save, and while the delete is out.
    page.width(SUPPLIER, 230);
    assert_eq!(page.said(), busy);
    page.stored(&save, COPY, 5);
    let delete = page.only_request("delete_own_view");
    page.page_size(200);
    assert_eq!(page.said(), busy);
    assert_eq!(page.screen["current"]["page_size"], 25);
    assert_eq!(page.screen["current"]["columns"][0]["width"], 200);
    // What would change nothing needs no refusal.
    page.page_size(25);
    assert!(page.said().is_empty());
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
}

/// The person's own view, deleted in another tab, then made again by a save whose answer is lost.
fn lose_the_second_create() -> Page {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let update = page.only_request("save_own_view");
    page.answer(&update, 404, json!({ "error": "not_found" }));
    let create = page.only_request("save_own_view");
    assert_eq!(create.request["version"], Value::Null);
    page.answer(&create, 0, Value::Null);
    page.nothing_sent();
    assert_eq!(page.save(), "failed");
    page.effects();
    page
}

/// What the server stored for the create whose answer [`lose_the_second_create`] lost.
fn made_again() -> Value {
    let mut view = with(own(), json!({ "id": id(201) }));
    view["columns"][0]["width"] = json!(200);
    view
}

/// A view another tab made under the same name, with other settings.
fn namesake() -> Value {
    with(made_again(), json!({ "page_size": 25 }))
}

/// None of `sent` would change or delete the other tab's view.
fn leaves_the_namesake_alone(sent: &[Sent]) {
    for sent in sent {
        assert!(!sent.request.to_string().contains(&id(201).to_string()));
    }
}

#[test]
fn a_retry_goes_on_with_the_view_that_was_stored() {
    let mut page = lose_the_second_create();
    // Renamed meanwhile, so that its name alone would not give it away.
    page.event(json!({
        "event": "edit_view", "name": "Ours", "columns": [id(STATUS)], "chips": null,
        "kanban": null
    }));
    page.named("retry_save");
    let find = page.only_request("load_views");
    assert_eq!(page.save(), "saving");
    page.answer(&find, 200, answer(vec![(copy(), 4), (made_again(), 1)]));
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["id"], json!(id(201)));
    assert_eq!(save.request["version"], 1);
    assert_eq!(save.request["view"]["name"], "Ours");
    assert_eq!(save.request["view"]["columns"][0], column(STATUS));
    page.stored(&save, 201, 2);
    assert_eq!(page.save(), "saved");
    assert_eq!(page.menu("own"), vec![(json!("Ours"), json!(false))]);
    assert_eq!(page.screen["menu"]["own"][0]["id"], json!(id(201)));

    // It was not stored after all: it is made now.
    let mut page = lose_the_second_create();
    page.named("retry_save");
    let find = page.only_request("load_views");
    page.answer(&find, 200, answer(vec![]));
    let create = page.only_request("save_own_view");
    assert_eq!(create.request["version"], Value::Null);
    assert_eq!(create.request["view"]["name"], "Mine");

    // The views could not be read: Retry is still there, and asks again.
    let mut page = lose_the_second_create();
    page.named("retry_save");
    let find = page.only_request("load_views");
    page.answer(&find, 503, Value::Null);
    page.nothing_sent();
    assert_eq!(page.save(), "failed");
    page.named("retry_save");
    page.only_request("load_views");
}

#[test]
fn deleting_a_view_whose_create_went_unanswered() {
    let delete_it = |page: &mut Page| {
        page.named("delete_view");
        page.event(json!({ "event": "confirmed", "question": "delete_view" }));
        page.effects();
        page.only_request("load_views")
    };
    let mut page = lose_the_second_create();
    let find = delete_it(&mut page);
    page.answer(&find, 200, answer(vec![(made_again(), 1)]));
    let delete = page.only_request("delete_own_view");
    assert_eq!(delete.request["id"], json!(id(201)));
    page.answer(&delete, 204, Value::Null);
    page.nothing_sent();
    assert_eq!(page.said(), ["The view was deleted."]);
    assert!(page.menu("own").is_empty());

    let mut page = lose_the_second_create();
    let find = delete_it(&mut page);
    page.answer(&find, 200, answer(vec![]));
    page.nothing_sent();
    assert!(page.menu("own").is_empty());

    let mut page = lose_the_second_create();
    let find = delete_it(&mut page);
    page.answer(&find, 0, Value::Null);
    page.nothing_sent();
    assert_eq!(
        page.said(),
        ["Nothing was removed, and your changes are still here. Try again."]
    );
    assert_eq!(page.menu("own").len(), 1);
}

#[test]
fn a_view_made_again_under_a_taken_name() {
    let refused = |own: Vec<(Value, i32)>| {
        let mut page = Page::open(false, own, Some(MINE));
        page.width(SUPPLIER, 200);
        page.named("save_timer");
        let update = page.only_request("save_own_view");
        page.answer(&update, 404, json!({ "error": "not_found" }));
        let create = page.only_request("save_own_view");
        page.effects();
        page.answer(&create, 409, json!({ "error": "name_taken" }));
        let find = page.only_request("load_views");
        (page, find)
    };
    // The view there is has the very settings that were sent: this one goes on with it.
    let (mut page, find) = refused(vec![(own(), 3)]);
    page.answer(&find, 200, answer(vec![(made_again(), 6)]));
    page.nothing_sent();
    assert!(page.said().is_empty());
    assert_eq!(page.save(), "saved");
    assert_eq!(page.screen["current"]["id"], json!(id(201)));

    // Another tab made a different view of that name: this one is kept apart from it.
    let (mut page, find) = refused(vec![(own(), 3)]);
    page.answer(&find, 200, answer(vec![(namesake(), 6)]));
    let sent = page.take();
    leaves_the_namesake_alone(&sent);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].request["version"], Value::Null);
    assert_eq!(sent[0].request["view"]["name"], "Mine (2)");
    assert_eq!(sent[0].request["view"]["columns"][0]["width"], 200);
    assert_eq!(
        page.said(),
        ["You already have a view called “Mine”, so this one is now called “Mine (2)”."]
    );

    // A different view took the name: that one is left alone, and this one gets a free name.
    let other = with(view(202, "Other"), json!({}));
    let (mut page, find) = refused(vec![(own(), 3), (other, 1)]);
    let renamed = view(202, "Mine");
    page.answer(
        &find,
        200,
        answer(vec![(renamed, 2), (view(203, "Mine (2)"), 1)]),
    );
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["version"], Value::Null);
    assert_eq!(save.request["view"]["name"], "Mine (3)");
    assert_eq!(
        page.said(),
        ["You already have a view called “Mine”, so this one is now called “Mine (3)”."]
    );
}

#[test]
fn a_retry_leaves_a_different_view_of_the_same_name_alone() {
    let mut page = lose_the_second_create();
    page.named("retry_save");
    let find = page.only_request("load_views");
    page.answer(&find, 200, answer(vec![(namesake(), 1)]));
    let sent = page.take();
    leaves_the_namesake_alone(&sent);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].request["version"], Value::Null);
    assert_eq!(sent[0].request["view"]["name"], "Mine (2)");
    assert_eq!(
        page.said(),
        ["You already have a view called “Mine”, so this one is now called “Mine (2)”."]
    );
    page.stored(&sent[0], 204, 1);
    assert_eq!(page.save(), "saved");
    assert_eq!(page.menu("own"), vec![(json!("Mine (2)"), json!(false))]);
}

#[test]
fn a_delete_leaves_a_different_view_of_the_same_name_alone() {
    let still_there = [
        "The view was deleted. Another view called “Mine” is still there. Reload the page to see it.",
    ];
    let delete_it = |page: &mut Page| {
        page.named("delete_view");
        page.event(json!({ "event": "confirmed", "question": "delete_view" }));
    };
    let mut page = lose_the_second_create();
    delete_it(&mut page);
    let find = page.only_request("load_views");
    page.effects();
    page.answer(&find, 200, answer(vec![(namesake(), 1)]));
    page.nothing_sent();
    assert_eq!(page.said(), still_there);
    assert!(page.menu("own").is_empty());
    assert_eq!(page.save(), "saved");

    // The same when the create is refused while the delete waits for it.
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let update = page.only_request("save_own_view");
    page.answer(&update, 404, json!({ "error": "not_found" }));
    let create = page.only_request("save_own_view");
    delete_it(&mut page);
    page.answer(&create, 409, json!({ "error": "name_taken" }));
    let find = page.only_request("load_views");
    page.effects();
    page.answer(&find, 200, answer(vec![(namesake(), 1)]));
    page.nothing_sent();
    assert_eq!(page.said(), still_there);
    assert!(page.menu("own").is_empty());
}

#[test]
fn a_rename_refused_after_another_tabs_change_goes_back() {
    let mut page = Page::open(false, vec![(own(), 3)], Some(MINE));
    page.event(json!({
        "event": "edit_view", "name": "Yours", "columns": [id(STATUS)], "chips": null,
        "kanban": null
    }));
    page.named("save_timer");
    let first = page.only_request("save_own_view");
    page.answer(
        &first,
        409,
        json!({ "error": "view_changed", "version": 8 }),
    );
    let second = page.only_request("save_own_view");
    page.effects();
    page.answer(&second, 409, json!({ "error": "name_taken" }));
    // The name the other tab stored is not known, so it is asked for.
    let find = page.only_request("load_views");
    let theirs = with(own(), json!({ "name": "Mine now" }));
    page.answer(
        &find,
        200,
        answer(vec![(view(202, "Yours"), 1), (theirs, 8)]),
    );
    assert_eq!(
        page.said(),
        ["You already have a view with that name. Choose a different name."]
    );
    let save = page.only_request("save_own_view");
    assert_eq!(save.request["id"], json!(id(MINE)));
    assert_eq!(save.request["version"], 8);
    assert_eq!(save.request["view"]["name"], "Mine now");
    assert_eq!(save.request["view"]["columns"][0], column(STATUS));
    page.stored(&save, MINE, 9);
    assert_eq!(page.save(), "saved");
}

#[test]
fn a_new_view_whose_answer_was_lost_can_be_retried() {
    let unreadable = json!({ "view": own() });
    for (status, body, said) in [
        (
            0,
            Value::Null,
            "The server could not be reached. Try again.",
        ),
        (200, Value::Null, "The server could not do that. Try again."),
        (200, unreadable, "The server could not do that. Try again."),
    ] {
        let mut page = Page::open(false, vec![], Some(OPEN));
        page.event(json!({ "event": "new_view", "name": "Late" }));
        let create = page.only_request("save_own_view");
        page.effects();
        page.answer(&create, status, body);
        page.nothing_sent();
        assert_eq!(page.said(), [said]);
        assert_eq!(page.screen["title"], "Late");
        assert_eq!(page.save(), "failed");
        page.named("retry_save");
        let find = page.only_request("load_views");
        let stored = with(create.request["view"].clone(), json!({ "id": id(201) }));
        page.answer(&find, 200, answer(vec![(stored, 1)]));
        page.nothing_sent();
        assert_eq!(page.save(), "saved");
        assert_eq!(page.screen["current"]["id"], json!(id(201)));
        assert_eq!(page.menu("own"), vec![(json!("Late"), json!(false))]);
    }
}

#[test]
fn a_copy_stays_listed_when_its_shared_view_goes_during_the_first_save() {
    let mut page = Page::open(true, vec![], Some(OPEN));
    page.width(SUPPLIER, 200);
    page.named("save_timer");
    let save = page.only_request("save_own_view");
    page.named("make_default");
    let default = page.only_request("set_default_view");
    page.answer(
        &default,
        409,
        json!({
            "error": "views_changed", "shared": [view(CLOSED, "Closed orders")],
            "default_view": null, "views_version": 9
        }),
    );
    let listed = vec![(json!("Open orders"), json!(false))];
    assert_eq!(page.menu("own"), listed);
    assert_eq!(page.screen["menu"]["own"][0]["open"], true);
    assert_eq!(page.screen["changed"], false);
    // It can be left and opened again from there.
    let entry = page.screen["menu"]["own"][0]["id"].clone();
    page.show(None);
    page.event(json!({ "event": "open_view", "id": entry }));
    assert_eq!(page.screen["title"], "Open orders");
    assert_eq!(page.screen["current"]["columns"][0]["width"], 200);
    // The answer was written before the shared view went; the copy is the person's own since.
    page.stored(&save, COPY, 1);
    page.nothing_sent();
    assert_eq!(page.menu("own"), listed);
    assert_eq!(page.screen["menu"]["own"][0]["id"], json!(id(COPY)));
    assert_eq!(page.screen["current"]["parent"], Value::Null);
    assert_eq!(page.save(), "saved");
}
