//! The rows of the list page, tested through the JSON the page and the client exchange.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::{Value, json};
use table_client::table::Table;
use uuid::Uuid;

const TITLE: u128 = 11;
const STATUS: u128 = 12;
const AMOUNT: u128 = 13;
const DUE: u128 = 14;
const NOTES: u128 = 15;
const LOCKED: u128 = 16;
const OWNER: u128 = 17;
const STAGE: u128 = 18;
const WHEN: u128 = 19;
const TAGS: u128 = 20;
const PAID: u128 = 21;
const SECRET: u128 = 22;
const CODE: u128 = 23;
const PRODUCT: u128 = 24;
const CUSTOMER: u128 = 25;
/// The repeating group.
const LINES: u128 = 3;

/// The open view, and another to change to.
const MINE: u128 = 200;
const OTHER: u128 = 201;
/// Item `n` has the identifier `ITEM + n`.
const ITEM: u128 = 1000;

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn item_id(number: u128) -> Uuid {
    id(ITEM + number)
}

fn with(mut value: Value, changes: Value) -> Value {
    for (key, change) in changes.as_object().unwrap() {
        value[key] = change.clone();
    }
    value
}

fn stamp(minute: u32, name: &str) -> Value {
    json!({ "at": format!("2026-12-01T10:{minute:02}:00.5Z"), "by": { "id": "x", "name": name } })
}

fn field(number: u128, name: &str, kind: Value, uses: Value) -> Value {
    let plain = json!({
        "column": id(number), "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    });
    json!({
        "column": {
            "schema": 1, "id": id(number), "level": "org", "name": name, "description": "",
            "group": "General", "kind": kind, "created": stamp(0, "Ann"), "changed": null
        },
        "uses": with(plain, uses)
    })
}

fn resolved() -> Value {
    let text =
        |multiline: bool| json!({ "kind": "text", "multiline": multiline, "max_length": 20 });
    let choice = |multiple: bool| {
        json!({
            "kind": "choice", "multiple": multiple,
            "choices": [
                { "value": "New", "colour": "#3355aa" },
                { "value": "Working", "colour": null },
                { "value": "Done", "colour": "#338855" }
            ]
        })
    };
    let date = |time: bool| json!({ "kind": "date", "time": time });
    let read_only = json!({ "read_only": true });
    json!({
        "id": id(1), "version": 1, "chain": [],
        "root": {
            "id": id(2), "name": "Item", "repeating": false,
            "fields": [
                field(TITLE, "Title", text(false), json!({})),
                field(STATUS, "Status", choice(false), json!({})),
                field(
                    AMOUNT, "Amount",
                    json!({ "kind": "number", "decimals": 2, "min": null, "max": "1000" }), json!({})
                ),
                field(DUE, "Due", date(false), json!({})),
                field(NOTES, "Notes", text(true), json!({})),
                field(LOCKED, "Locked", text(false), read_only.clone()),
                field(
                    OWNER, "Owner",
                    json!({ "kind": "person", "multiple": false, "groups": false }), json!({})
                ),
                field(STAGE, "Stage", choice(false), read_only),
                field(WHEN, "When", date(true), json!({})),
                field(TAGS, "Tags", choice(true), json!({})),
                field(PAID, "Paid", json!({ "kind": "yes_no", "default": false }), json!({})),
                field(SECRET, "Secret", text(false), json!({ "hidden": true })),
                field(CODE, "Code", text(false), json!({ "required": true })),
                field(
                    CUSTOMER, "Customer",
                    json!({ "kind": "lookup", "list": id(8), "shown": id(9) }), json!({})
                )
            ],
            "groups": [{
                "id": id(LINES), "name": "Lines", "repeating": true,
                "fields": [field(PRODUCT, "Product", text(false), json!({}))], "groups": []
            }]
        }
    })
}

fn view(number: u128, changes: Value) -> Value {
    let columns: Vec<Value> = [TITLE, STATUS, AMOUNT, DUE, PRODUCT, SECRET]
        .map(|column| json!({ "column": id(column), "width": null }))
        .to_vec();
    with(
        json!({
            "id": id(number), "name": format!("View {number}"), "parent": null,
            "columns": columns, "filters": [], "sort": [], "page_size": 50, "mode": "table",
            "kanban": null, "pinned": []
        }),
        changes,
    )
}

fn kanban(column: u128, order: &[&str]) -> Value {
    json!({ "mode": "kanban", "kanban": { "column": id(column), "order": order } })
}

/// Item `number` as a query answers it, last saved by Ann in minute 1.
fn item(number: u128) -> Value {
    json!({
        "id": item_id(number), "version": format!("a{number}"),
        "values": {
            id(TITLE).to_string(): format!("Item {number}"),
            id(STATUS).to_string(): "New",
            id(AMOUNT).to_string(): "4.00",
            id(CODE).to_string(): "C"
        },
        "groups": {}, "created": stamp(0, "Ann"), "modified": stamp(1, "Ann")
    })
}

/// `item` with another value, version and time, as `by` saved it.
fn saved(
    mut item: Value,
    column: u128,
    value: Value,
    version: &str,
    minute: u32,
    by: &str,
) -> Value {
    item["values"][id(column).to_string()] = value;
    item["version"] = json!(version);
    item["modified"] = stamp(minute, by);
    item
}

/// The body of an item route: the item, its version apart from it, and an error if it was refused.
fn item_body(mut item: Value, error: Option<&str>) -> Value {
    let version = item["version"].take();
    item.as_object_mut().unwrap().remove("version");
    let mut body = json!({ "item": item, "version": version });
    if let Some(error) = error {
        body["error"] = json!(error);
    }
    body
}

fn items(numbers: std::ops::Range<u128>) -> Vec<Value> {
    numbers.map(item).collect()
}

fn rows_body(items: Vec<Value>, total: u64, pinned: Vec<Value>) -> Value {
    json!({ "items": items, "total": total, "pinned": pinned, "dropped": 0 })
}

#[derive(Clone, Debug)]
struct Sent {
    number: u64,
    request: Value,
}

impl Sent {
    fn window(&self) -> (i64, i64) {
        let body = &self.request["body"];
        (
            body["offset"].as_i64().unwrap(),
            body["limit"].as_i64().unwrap(),
        )
    }
}

/// The page: it passes events in, keeps the last screen, and collects what it is told to do.
struct Page {
    table: Table,
    screen: Value,
    sent: Vec<Sent>,
    /// The saves of views, apart from what the rows ask for.
    view_saves: Vec<Sent>,
    effects: Vec<Value>,
    ids: u128,
}

impl Page {
    fn new(can: Value) -> Self {
        let config = json!({
            "resolved": resolved(),
            "can": with(
                json!({ "add": true, "edit": true, "delete": true, "manage": false }), can
            ),
            "today": "2026-12-11"
        });
        Self {
            table: Table::from_json(&config.to_string()).unwrap(),
            screen: Value::Null,
            sent: Vec::new(),
            view_saves: Vec::new(),
            effects: Vec::new(),
            ids: 9000,
        }
    }

    /// A page showing a view with these settings, whose first query is not answered yet.
    fn loading(can: Value, changes: Value) -> Self {
        let mut page = Self::new(can);
        page.event(json!({ "event": "started", "remembered": id(MINE) }));
        let own = |view: Value| json!({ "view": view, "version": 1 });
        page.event(json!({
            "event": "answered", "number": 1, "status": 200,
            "body": {
                "shared": [], "default_view": null, "views_version": 0,
                "personal": [own(view(MINE, changes)), own(view(OTHER, json!({})))]
            }
        }));
        page.effects.clear();
        page
    }

    /// A page with these rows on screen.
    fn showing(changes: Value, body: Value) -> Self {
        let mut page = Self::loading(json!({}), changes);
        let query = page.only("run_query");
        page.answer(&query, 200, body);
        page
    }

    /// A page with items 1 to 3 in a table.
    fn table() -> Self {
        Self::showing(json!({}), rows_body(items(1..4), 3, vec![]))
    }

    /// A page with items 1 to 3 in lanes by status.
    fn lanes() -> Self {
        Self::showing(kanban(STATUS, &[]), rows_body(items(1..4), 3, vec![]))
    }

    fn event(&mut self, mut event: Value) {
        self.ids += 1;
        event["new_id"] = json!(id(self.ids));
        let update: Value =
            serde_json::from_str(&self.table.handle_text(&event.to_string())).unwrap();
        if !update["screen"].is_null() {
            self.screen = update["screen"]["rows"].clone();
        }
        for effect in update["effects"].as_array().unwrap() {
            if effect["effect"] == "send" {
                let sent = Sent {
                    number: effect["number"].as_u64().unwrap(),
                    request: effect["request"].clone(),
                };
                let name = sent.request["request"].as_str().unwrap();
                if name.ends_with("view") {
                    self.view_saves.push(sent);
                } else {
                    self.sent.push(sent);
                }
            } else {
                self.effects.push(effect.clone());
            }
        }
        self.sent
            .retain(|sent| sent.request["request"] != "load_views");
    }

    fn answer(&mut self, to: &Sent, status: u16, body: Value) {
        self.event(
            json!({ "event": "answered", "number": to.number, "status": status, "body": body }),
        );
    }

    /// The one request sent since the last look, which must be a `name`.
    fn only(&mut self, name: &str) -> Sent {
        let sent = std::mem::take(&mut self.sent);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].request["request"], name);
        sent[0].clone()
    }

    fn nothing_sent(&mut self) {
        assert!(self.sent.is_empty(), "{:?}", self.sent);
    }

    fn said(&mut self) -> Vec<String> {
        std::mem::take(&mut self.effects)
            .iter()
            .filter(|effect| effect["effect"] == "say")
            .map(|effect| effect["text"].as_str().unwrap().to_owned())
            .collect()
    }

    fn start(&mut self, row: u128, column: u128) {
        self.event(json!({ "event": "start_cell", "row": item_id(row), "column": id(column) }));
    }

    fn finish(&mut self, value: Value, by: &str) {
        self.event(json!({ "event": "finish_cell", "value": value, "by": by }));
    }

    fn drop_card(&mut self, row: u128, lane: Value) {
        self.event(json!({ "event": "drop_card", "row": item_id(row), "lane": lane }));
    }

    fn go_to(&mut self, page: u32) {
        self.event(json!({ "event": "go_to_page", "page": page }));
    }

    fn filter(&mut self, text: &str) {
        self.event(json!({
            "event": "set_filter", "column": id(TITLE),
            "condition": { "op": "contains", "text": text }
        }));
    }

    fn refresh(&mut self) {
        self.event(json!({ "event": "refresh" }));
    }

    /// Answers a query as a server does that now holds `all`, in this order.
    fn serve_to(&mut self, query: &Sent, all: &[Value]) {
        let (offset, limit) = query.window();
        let window = all
            .iter()
            .skip(offset.try_into().unwrap())
            .take(limit.try_into().unwrap());
        let body = rows_body(
            window.cloned().collect(),
            all.len().try_into().unwrap(),
            vec![],
        );
        self.answer(query, 200, body);
    }

    /// Answers the query that is out, and those that follow it, from `all`.
    fn serve(&mut self, all: &[Value]) {
        while !self.sent.is_empty() {
            let query = self.only("run_query");
            self.serve_to(&query, all);
        }
    }

    /// Reads lanes again with 425 items, where the server goes over from `before` to `after` once
    /// the first of the three windows is answered.
    fn serve_changing(&mut self, before: &[Value], after: &[Value]) {
        let first = self.only("run_query");
        assert_eq!(first.window(), (0, 200));
        self.serve_to(&first, before);
        for _ in 0..2 {
            let next = self.only("run_query");
            self.serve_to(&next, after);
        }
    }

    /// The number of cards in each lane, those not shown included.
    fn totals(&self) -> Vec<u64> {
        let lanes = self.screen["lanes"]["lanes"].as_array().unwrap();
        lanes
            .iter()
            .map(|lane| lane["total"].as_u64().unwrap())
            .collect()
    }

    /// The titles of a part of the screen, `rows` or `pinned`.
    fn titles(&self, part: &str) -> Vec<&str> {
        self.screen[part]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["title"].as_str().unwrap())
            .collect()
    }

    fn row(&self, number: u128) -> &Value {
        self.screen["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(item_id(number)))
            .unwrap()
    }

    fn value(&self, row: u128, column: u128) -> &Value {
        &self.row(row)["values"][id(column).to_string()]
    }

    /// Each lane's value and the titles of its cards.
    fn cards(&self) -> Vec<(Value, Vec<&str>)> {
        self.screen["lanes"]["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lane| {
                let cards = lane["cards"].as_array().unwrap();
                let titles = cards.iter().map(|card| card["title"].as_str().unwrap());
                (lane["value"].clone(), titles.collect())
            })
            .collect()
    }

    /// The value of the lane that holds a card.
    fn lane_of(&self, number: u128) -> Value {
        let title = format!("Item {number}");
        let lanes = self.cards();
        let holding: Vec<_> = lanes
            .iter()
            .filter(|(_, cards)| cards.contains(&title.as_str()))
            .collect();
        assert_eq!(holding.len(), 1, "{lanes:?}");
        holding[0].0.clone()
    }
}

// Loading and paging.

#[test]
fn the_first_rows_load_with_the_view() {
    let mut page = Page::new(json!({}));
    page.event(json!({ "event": "started", "remembered": null }));
    assert_eq!(page.screen["state"], "loading");
    assert_eq!(page.screen["rows"], json!([]));
    // Nothing can be asked for before the view is known.
    page.refresh();
    page.go_to(2);
    page.nothing_sent();

    let filter = json!([{ "column": id(TITLE), "condition": { "op": "contains", "text": "a" } }]);
    let sort = json!([{ "column": id(AMOUNT), "descending": true }]);
    let mut page = Page::loading(
        json!({}),
        json!({ "filters": filter, "sort": sort, "pinned": [item_id(9)], "page_size": 25 }),
    );
    let query = page.only("run_query");
    assert_eq!(
        query.request,
        json!({
            "request": "run_query",
            "body": {
                "filters": filter, "sort": sort, "pinned": [item_id(9)], "offset": 0, "limit": 25
            }
        })
    );
    assert_eq!(page.screen["state"], "loading");
    page.answer(&query, 200, rows_body(items(1..3), 2, vec![item(9)]));
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.screen["message"], Value::Null);
    assert_eq!(page.titles("rows"), ["Item 1", "Item 2"]);
    assert_eq!(page.titles("pinned"), ["Item 9"]);
    assert_eq!(page.screen["total"], 2);
    assert_eq!(page.screen["lanes"], Value::Null);
    assert_eq!(page.screen["chips"], Value::Null);
    assert_eq!(page.screen["cell"], Value::Null);
    page.nothing_sent();
}

#[test]
fn late_answers_are_ignored() {
    let mut page = Page::table();
    page.filter("first");
    let first = page.only("run_query");
    page.filter("second");
    let second = page.only("run_query");
    assert_eq!(
        second.request["body"]["filters"][0]["condition"]["text"],
        "second"
    );
    page.answer(&second, 200, rows_body(vec![item(22)], 1, vec![]));
    page.answer(&first, 200, rows_body(vec![item(11)], 1, vec![]));
    assert_eq!(page.titles("rows"), ["Item 22"]);
    assert_eq!(page.screen["state"], "ready");

    // In the order sent, the first is not shown either.
    page.filter("third");
    let third = page.only("run_query");
    page.filter("fourth");
    let fourth = page.only("run_query");
    page.answer(&third, 500, Value::Null);
    assert_eq!(page.screen["state"], "loading");
    assert_eq!(page.titles("rows"), ["Item 22"]);
    page.answer(&fourth, 200, rows_body(vec![item(44)], 1, vec![]));
    assert_eq!(page.titles("rows"), ["Item 44"]);
}

#[test]
fn only_filters_sort_pins_size_and_mode_reload() {
    let mut page = Page::table();
    page.event(json!({ "event": "set_width", "column": id(TITLE), "px": 200 }));
    assert_eq!(page.screen["columns"][0]["width"], 200);
    page.event(json!({
        "event": "edit_view", "name": "Mine", "columns": [id(STATUS), id(TITLE)], "chips": null,
        "kanban": null
    }));
    let names = |page: &Page| -> Vec<Value> {
        page.screen["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|head| head["column"]["name"].clone())
            .collect()
    };
    // A hidden field and a group's field stay in the view but are not columns of the table.
    assert_eq!(names(&page), ["Status", "Title"]);
    page.nothing_sent();

    for (event, offset) in [
        (json!({ "event": "toggle_pin", "row": item_id(2) }), 50),
        (json!({ "event": "cycle_sort", "column": id(TITLE) }), 0),
        (
            json!({ "event": "set_filter", "column": id(TITLE), "condition": { "op": "contains", "text": "a" } }),
            0,
        ),
        (json!({ "event": "clear_all" }), 0),
        (json!({ "event": "set_mode", "mode": "chips" }), 0),
        (json!({ "event": "open_view", "id": id(OTHER) }), 0),
        (json!({ "event": "refresh" }), 50),
    ] {
        page.go_to(2);
        let query = page.only("run_query");
        page.answer(&query, 200, rows_body(items(51..60), 59, vec![]));
        assert_eq!(page.screen["page"], 2);
        page.event(event.clone());
        let query = page.only("run_query");
        assert_eq!(query.window(), (offset, 50), "{event}");
        page.answer(&query, 200, rows_body(items(1..51), 59, vec![]));
        page.go_to(1);
        page.sent.clear();
    }
    page.event(json!({ "event": "set_page_size", "size": 25 }));
    assert_eq!(page.only("run_query").window(), (0, 25));
}

#[test]
fn numbers_continue_across_pages() {
    let mut page = Page::table();
    page.go_to(3);
    let query = page.only("run_query");
    assert_eq!(query.window(), (100, 50));
    // The rows of page 1 keep their numbers until the answer is here.
    assert_eq!(page.screen["page"], 1);
    assert_eq!(page.screen["rows"][0]["number"], 1);
    page.answer(&query, 200, rows_body(items(101..151), 170, vec![item(9)]));
    assert_eq!(page.screen["rows"][0]["number"], 101);
    assert_eq!(page.screen["rows"][49]["number"], 150);
    assert_eq!(page.screen["pinned"][0]["number"], Value::Null);
    assert_eq!(page.screen["total"], 170);
    assert_eq!(page.screen["page"], 3);
    assert_eq!(page.screen["pages"], 4);
    assert_eq!(page.screen["first"], 101);
    assert_eq!(page.screen["last"], 150);

    page.filter("nothing");
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(vec![], 0, vec![]));
    for (name, expected) in [
        ("page", 1),
        ("pages", 1),
        ("first", 0),
        ("last", 0),
        ("total", 0),
    ] {
        assert_eq!(page.screen[name], expected, "{name}");
    }
}

#[test]
fn the_page_on_screen_is_not_asked_for_again() {
    let mut page = Page::table();
    page.go_to(1);
    page.go_to(0);
    page.nothing_sent();
    page.go_to(2);
    let query = page.only("run_query");
    page.go_to(2);
    page.nothing_sent();
    // After a failure the same page can be tried again.
    page.answer(&query, 503, Value::Null);
    page.go_to(2);
    assert_eq!(page.only("run_query").window(), (50, 50));
}

#[test]
fn a_page_past_the_end_goes_to_the_last() {
    let mut page = Page::table();
    page.go_to(9);
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(vec![], 101, vec![]));
    let last = page.only("run_query");
    assert_eq!(last.window(), (100, 50));
    assert_eq!(page.screen["state"], "loading");
    page.answer(&last, 200, rows_body(items(101..102), 101, vec![]));
    assert_eq!(page.screen["page"], 3);
    assert_eq!(page.titles("rows"), ["Item 101"]);

    // A full last page is not followed by an empty one, and no rows at all is page 1.
    page.go_to(9);
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(vec![], 100, vec![]));
    let last = page.only("run_query");
    assert_eq!(last.window(), (50, 50));
    page.answer(&last, 200, rows_body(vec![], 0, vec![]));
    let first = page.only("run_query");
    assert_eq!(first.window(), (0, 50));
    page.answer(&first, 200, rows_body(vec![], 0, vec![]));
    assert_eq!(page.screen["page"], 1);
    assert_eq!(page.screen["state"], "ready");
    page.nothing_sent();
}

#[test]
fn a_failed_query_keeps_the_rows_until_refresh() {
    let mut page = Page::table();
    for (status, body, message) in [
        (
            0,
            Value::Null,
            "The server could not be reached. Try again.",
        ),
        (
            401,
            json!({ "error": "not_signed_in" }),
            "You were signed out. Sign in and try again.",
        ),
        (
            422,
            json!({ "error": "invalid_view", "column": id(AMOUNT) }),
            "The view’s setting for Amount can’t be used. Change or remove it and try again.",
        ),
        (
            422,
            json!({ "error": "invalid_view" }),
            "This view’s filters or sort can’t be used. Change them and try again.",
        ),
        (
            503,
            json!({ "error": "structure_pending" }),
            "This list’s structure is being updated. Try again in a moment.",
        ),
        (
            403,
            json!({ "error": "forbidden" }),
            "You don’t have permission to do that.",
        ),
        (
            403,
            json!({ "error": "archived" }),
            "This site is archived, so nothing in it can be changed. An administrator can \
             reactivate it.",
        ),
        (
            507,
            json!({ "error": "quota_exceeded" }),
            "This site has no room left under its storage quota. Delete or purge what is not \
             needed, or ask an administrator for more.",
        ),
        (
            503,
            json!({ "error": "unavailable" }),
            "The server is busy or its database is unavailable. Try again in a moment.",
        ),
        (
            422,
            json!({ "error": "invalid_time_zone" }),
            "That is not a known time zone. Use one like UTC or Europe/London.",
        ),
        (
            400,
            json!({ "error": "bad_request" }),
            "The server could not read that request. Reload the page and try again.",
        ),
        (
            422,
            json!({ "error": "invalid_request" }),
            "That change is not allowed.",
        ),
        (413, json!({ "error": "too_large" }), "That is too large."),
        (
            200,
            json!({ "items": "nonsense" }),
            "The server could not do that. Try again.",
        ),
    ] {
        page.refresh();
        let query = page.only("run_query");
        page.answer(&query, status, body);
        assert_eq!(page.screen["state"], "failed");
        assert_eq!(page.screen["message"], message);
        assert_eq!(page.titles("rows"), ["Item 1", "Item 2", "Item 3"]);
        page.nothing_sent();
    }
    page.refresh();
    let query = page.only("run_query");
    assert_eq!(page.screen["state"], "loading");
    assert_eq!(page.screen["message"], Value::Null);
    page.answer(&query, 200, rows_body(items(4..5), 1, vec![]));
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.titles("rows"), ["Item 4"]);
}

#[test]
fn a_refused_change_shows_no_old_rows() {
    let filter = json!({
        "event": "set_filter", "column": id(TITLE), "condition": { "op": "contains", "text": "a" }
    });
    let on_page_two = || {
        let mut page = Page::showing(json!({}), rows_body(items(1..51), 60, vec![item(9)]));
        page.go_to(2);
        let query = page.only("run_query");
        page.answer(&query, 200, rows_body(items(51..61), 60, vec![item(9)]));
        page
    };
    for (event, status, error) in [
        (filter.clone(), 422, "invalid_view"),
        (
            json!({ "event": "open_view", "id": id(OTHER) }),
            503,
            "unavailable",
        ),
        (
            json!({ "event": "cycle_sort", "column": id(TITLE) }),
            503,
            "unavailable",
        ),
        (
            json!({ "event": "toggle_pin", "row": item_id(51) }),
            503,
            "unavailable",
        ),
        (
            json!({ "event": "set_page_size", "size": 25 }),
            503,
            "unavailable",
        ),
        (
            json!({ "event": "set_mode", "mode": "chips" }),
            503,
            "unavailable",
        ),
    ] {
        let mut page = on_page_two();
        page.event(event.clone());
        let query = page.only("run_query");
        page.answer(&query, status, json!({ "error": error }));
        assert_eq!(page.screen["state"], "failed", "{event}");
        assert!(page.screen["message"].is_string());
        for (name, expected) in [
            ("rows", json!([])),
            ("pinned", json!([])),
            ("total", json!(0)),
            ("page", json!(1)),
            ("pages", json!(1)),
            ("first", json!(0)),
            ("last", json!(0)),
        ] {
            assert_eq!(page.screen[name], expected, "{event} {name}");
        }
        page.refresh();
        let query = page.only("run_query");
        page.answer(&query, 200, rows_body(items(1..3), 2, vec![]));
        assert_eq!(page.titles("rows"), ["Item 1", "Item 2"]);
    }

    // A page that can't be read leaves the one on screen, with its number.
    let mut page = on_page_two();
    page.go_to(1);
    let query = page.only("run_query");
    page.answer(&query, 503, Value::Null);
    assert_eq!(page.screen["state"], "failed");
    assert_eq!(page.screen["page"], 2);
    assert_eq!(page.screen["rows"][0]["number"], 51);
    assert_eq!(page.titles("pinned"), ["Item 9"]);

    // So do settings that are back to what the rows were read with.
    let mut page = Page::table();
    page.event(filter);
    page.event(json!({ "event": "clear_all" }));
    let query = page.sent.pop().unwrap();
    page.answer(&query, 503, Value::Null);
    assert_eq!(page.titles("rows").len(), 3);

    // So does the copy that a first change makes of All items: it is still the same view.
    let mut page = Page::table();
    page.event(json!({ "event": "open_view", "id": null }));
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(1..4), 3, vec![]));
    page.event(json!({ "event": "set_width", "column": id(TITLE), "px": 200 }));
    page.refresh();
    let query = page.only("run_query");
    page.answer(&query, 503, Value::Null);
    assert_eq!(page.titles("rows").len(), 3);

    // Lanes are no different.
    let mut page = Page::lanes();
    page.filter("a");
    let query = page.only("run_query");
    page.answer(&query, 503, Value::Null);
    assert_eq!(page.totals(), [0, 0, 0, 0]);
}

#[test]
fn retry_reads_rows_the_server_did_not_give() {
    let retry = json!({ "event": "retry_save" });
    // Without a failure there is nothing to read again.
    let mut page = Page::table();
    page.event(retry.clone());
    page.nothing_sent();

    for (status, again) in [
        (0, true),
        (500, true),
        (503, true),
        (400, false),
        (403, false),
        (422, false),
    ] {
        let mut page = Page::table();
        page.event(json!({ "event": "cycle_sort", "column": id(TITLE) }));
        let query = page.only("run_query");
        page.answer(&query, status, Value::Null);
        assert_eq!(page.screen["state"], "failed", "{status}");
        page.event(retry.clone());
        if !again {
            page.nothing_sent();
            assert_eq!(page.screen["state"], "failed", "{status}");
            continue;
        }
        let second = page.only("run_query");
        assert_eq!(second.request, query.request);
        assert_eq!(page.screen["state"], "loading");
        // They are on their way now, so another Retry asks for nothing.
        page.event(retry.clone());
        page.nothing_sent();
        page.answer(&second, 200, rows_body(items(1..3), 2, vec![]));
        assert_eq!(page.titles("rows"), ["Item 1", "Item 2"]);
        page.event(retry.clone());
        page.nothing_sent();
    }

    // When the view could not be saved either, one Retry sends each of the two once.
    let mut page = Page::table();
    page.event(json!({ "event": "cycle_sort", "column": id(TITLE) }));
    page.event(json!({ "event": "save_timer" }));
    let query = page.only("run_query");
    let saves = std::mem::take(&mut page.view_saves);
    assert_eq!(saves.len(), 1, "{saves:?}");
    page.answer(&query, 0, Value::Null);
    page.answer(&saves[0], 0, Value::Null);
    page.nothing_sent();
    assert!(page.view_saves.is_empty(), "{:?}", page.view_saves);
    page.event(retry.clone());
    assert_eq!(page.only("run_query").request, query.request);
    assert_eq!(page.view_saves.len(), 1, "{:?}", page.view_saves);
    assert_eq!(page.view_saves[0].request, saves[0].request);

    // Refresh first and Retry after it are one request too.
    let mut page = Page::table();
    page.refresh();
    let query = page.only("run_query");
    page.answer(&query, 0, Value::Null);
    page.refresh();
    page.only("run_query");
    page.event(retry);
    page.nothing_sent();
}

#[test]
fn headings_say_how_a_column_is_sorted_and_filtered() {
    let columns = [TITLE, STATUS, TAGS, LOCKED]
        .map(|column| json!({ "column": id(column), "width": 90 }))
        .to_vec();
    let page = Page::showing(
        json!({
            "columns": columns,
            "sort": [
                { "column": id(AMOUNT), "descending": false }, { "column": id(STATUS), "descending": true }
            ],
            "filters": [{ "column": id(TITLE), "condition": { "op": "contains", "text": "a" } }]
        }),
        rows_body(vec![], 0, vec![]),
    );
    let heads: Vec<Value> = page.screen["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|head| {
            assert_eq!(head["width"], 90);
            assert!(head["column"]["kind"]["kind"].is_string());
            json!([
                head["column"]["name"],
                head["sort"],
                head["filtered"],
                head["sortable"],
                head["editable"]
            ])
        })
        .collect();
    assert_eq!(
        heads,
        [
            json!(["Title", null, true, true, true]),
            json!(["Status", { "descending": true, "priority": 2 }, false, true, true]),
            json!(["Tags", null, false, false, false]),
            json!(["Locked", null, false, true, false]),
        ]
    );
}

#[test]
fn a_row_goes_by_its_first_text() {
    let mut unnamed = item(1);
    unnamed["values"][id(TITLE).to_string()] = json!("  ");
    let mut page = Page::showing(json!({}), rows_body(vec![unnamed, item(2)], 2, vec![]));
    assert_eq!(page.titles("rows"), ["Untitled item", "Item 2"]);
    assert_eq!(page.row(2)["version"], "a2");
    assert_eq!(page.value(2, AMOUNT), "4.00");
    page.nothing_sent();
}

#[test]
fn a_row_can_be_pinned_and_on_the_page() {
    let page = Page::showing(
        json!({ "pinned": [item_id(2)] }),
        rows_body(items(1..4), 3, vec![item(2)]),
    );
    assert_eq!(page.titles("pinned"), ["Item 2"]);
    assert_eq!(page.titles("rows"), ["Item 1", "Item 2", "Item 3"]);
    let page = Page::showing(
        with(kanban(STATUS, &[]), json!({ "pinned": [item_id(2)] })),
        rows_body(items(1..4), 3, vec![item(2)]),
    );
    // A card is in one lane once, pinned ones first.
    assert_eq!(
        page.cards()[0],
        (json!("New"), vec!["Item 2", "Item 1", "Item 3"])
    );
}

// Commands and details.

#[test]
fn commands_follow_permissions() {
    let commands = |can: Value, changes: Value| {
        let mut page = Page::loading(can, changes);
        let query = page.only("run_query");
        page.answer(&query, 200, rows_body(items(1..2), 1, vec![item(9)]));
        (page.row(1)["commands"].clone(), page)
    };
    let pins = json!({ "pinned": [item_id(9)] });
    let (all, page) = commands(json!({}), pins.clone());
    assert_eq!(all, json!(["details", "edit", "history", "pin", "delete"]));
    assert_eq!(
        page.screen["pinned"][0]["commands"],
        json!(["details", "edit", "history", "unpin", "delete"])
    );
    let (chips, _) = commands(json!({}), json!({ "mode": "chips" }));
    assert_eq!(chips, json!(["edit", "history", "pin", "delete"]));

    let (read, mut page) = commands(json!({ "edit": false, "delete": false }), pins);
    assert_eq!(read, json!(["details", "history", "pin"]));
    assert_eq!(page.screen["columns"][0]["editable"], false);
    page.start(1, TITLE);
    assert_eq!(page.screen["cell"], Value::Null);
    page.event(json!({ "event": "delete_row", "row": item_id(1) }));
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    page.nothing_sent();
    assert!(page.effects.is_empty());

    let mut page = Page::loading(json!({ "edit": false }), kanban(STATUS, &[]));
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(1..2), 1, vec![]));
    assert_eq!(page.screen["lanes"]["movable"], false);
    page.drop_card(1, json!("Done"));
    assert_eq!(page.lane_of(1), "New");
    page.nothing_sent();
}

#[test]
fn details_load_when_opened_and_follow_the_row() {
    let full = |version: &str, minute: u32, product: &str| {
        let item = saved(item(1), AMOUNT, json!("5.00"), version, minute, "Bob");
        let entry = json!({ "id": id(70), "values": { id(PRODUCT).to_string(): product } });
        item_body(
            with(
                item,
                json!({ "groups": { id(LINES).to_string(): [entry] } }),
            ),
            None,
        )
    };
    let mut page = Page::table();
    let toggle = json!({ "event": "toggle_details", "row": item_id(1) });
    page.event(toggle.clone());
    let get = page.only("get_row");
    assert_eq!(get.request["id"], json!(item_id(1)));
    assert_eq!(
        page.screen["details"],
        json!([{ "row": item_id(1), "state": "loading", "message": null, "groups": null }])
    );
    page.answer(&get, 200, full("b1", 2, "Chair"));
    assert_eq!(page.screen["details"][0]["state"], "ready");
    let product = |page: &Page| {
        page.screen["details"][0]["groups"][id(LINES).to_string()][0]["values"]
            [id(PRODUCT).to_string()]
        .clone()
    };
    assert_eq!(product(&page), "Chair");
    // The item was newer than the row, so the row takes it.
    assert_eq!(page.row(1)["version"], "b1");
    page.nothing_sent();

    // The same version again needs no new details. Another one does, and the old stay until then.
    page.refresh();
    let query = page.only("run_query");
    let same = saved(item(1), AMOUNT, json!("5.00"), "b1", 2, "Bob");
    page.answer(&query, 200, rows_body(vec![same], 1, vec![]));
    page.nothing_sent();
    page.refresh();
    let query = page.only("run_query");
    let newer = saved(item(1), AMOUNT, json!("6.00"), "c1", 3, "Bob");
    page.answer(&query, 200, rows_body(vec![newer], 1, vec![]));
    let get = page.only("get_row");
    assert_eq!(product(&page), "Chair");
    page.answer(&get, 503, Value::Null);
    assert_eq!(page.screen["details"][0]["state"], "failed");
    assert_eq!(
        page.screen["details"][0]["message"],
        "The server could not do that. Try again."
    );

    // Refresh asks for them again, although the row is the same.
    page.refresh();
    let sent = std::mem::take(&mut page.sent);
    let names: Vec<&Value> = sent.iter().map(|sent| &sent.request["request"]).collect();
    assert_eq!(names, ["run_query", "get_row"]);
    assert_eq!(page.screen["details"][0]["state"], "loading");
    page.answer(&sent[1], 503, Value::Null);
    page.nothing_sent();

    // Closed and opened again, it asks again. An answer after closing is ignored.
    page.event(toggle.clone());
    assert_eq!(page.screen["details"], json!([]));
    page.event(toggle.clone());
    let get = page.only("get_row");
    page.event(toggle);
    page.answer(&get, 200, full("d1", 4, "Desk"));
    assert_eq!(page.screen["details"], json!([]));
}

#[test]
fn a_saved_cell_updates_open_details() {
    let mut page = Page::table();
    page.event(json!({ "event": "toggle_details", "row": item_id(1) }));
    let get = page.only("get_row");
    page.start(1, TITLE);
    page.finish(json!("Renamed"), "enter");
    let patch = page.only("patch_row");
    let groups = json!({ "groups": { id(LINES).to_string(): [{ "id": id(70), "values": {} }] } });
    let new = with(
        saved(item(1), TITLE, json!("Renamed"), "b1", 2, "Me"),
        groups.clone(),
    );
    page.answer(&patch, 200, item_body(new, None));
    assert_eq!(page.screen["details"][0]["state"], "ready");
    assert_eq!(page.screen["details"][0]["groups"], groups["groups"]);
    // The older answer comes too late for the details and for the row.
    page.answer(&get, 200, item_body(item(1), None));
    assert_eq!(page.screen["details"][0]["groups"], groups["groups"]);
    assert_eq!(page.titles("rows")[0], "Renamed");
    page.nothing_sent();
}

#[test]
fn details_close_on_sort_filter_and_page() {
    let close = [
        json!({ "event": "cycle_sort", "column": id(TITLE) }),
        json!({ "event": "set_filter", "column": id(TITLE), "condition": { "op": "contains", "text": "a" } }),
        json!({ "event": "go_to_page", "page": 2 }),
        json!({ "event": "open_view", "id": id(OTHER) }),
    ];
    for event in close {
        let mut page = Page::table();
        page.event(json!({ "event": "toggle_details", "row": item_id(1) }));
        page.event(json!({ "event": "toggle_details", "row": item_id(2) }));
        assert_eq!(page.screen["details"].as_array().unwrap().len(), 2);
        page.event(event.clone());
        assert_eq!(page.screen["details"], json!([]), "{event}");
    }
    let mut page = Page::table();
    page.event(json!({ "event": "toggle_details", "row": item_id(1) }));
    page.only("get_row");
    page.event(json!({ "event": "toggle_pin", "row": item_id(3) }));
    let query = page.only("run_query");
    assert_eq!(page.screen["details"].as_array().unwrap().len(), 1);
    // Details go with their row.
    page.answer(&query, 200, rows_body(items(2..3), 1, vec![item(3)]));
    assert_eq!(page.screen["details"], json!([]));
    page.nothing_sent();
}

// Cells.

#[test]
fn a_cell_is_saved_with_its_rows_version() {
    let mut page = Page::table();
    page.start(2, AMOUNT);
    assert_eq!(
        page.screen["cell"],
        json!({
            "row": item_id(2), "column": id(AMOUNT), "value": "4.00", "reason": null, "saving": false
        })
    );
    page.finish(json!(" +007.5 "), "enter");
    let patch = page.only("patch_row");
    assert_eq!(
        patch.request,
        json!({
            "request": "patch_row", "id": item_id(2),
            "body": { "values": { id(AMOUNT).to_string(): "7.50" }, "version": "a2" }
        })
    );
    assert_eq!(page.screen["cell"]["saving"], true);
    // Enter is followed by the loss of focus, and Escape can't call the save back.
    page.finish(json!("7.5"), "leave");
    page.event(json!({ "event": "cancel_cell" }));
    page.nothing_sent();
    assert_eq!(page.screen["cell"]["saving"], true);

    let new = saved(item(2), AMOUNT, json!("7.50"), "b2", 2, "Me");
    page.answer(&patch, 200, item_body(new, None));
    assert_eq!(page.screen["cell"], Value::Null);
    assert_eq!(page.value(2, AMOUNT), "7.50");
    assert_eq!(page.row(2)["version"], "b2");
    assert_eq!(page.said(), ["The field was saved."]);
    // The row stays where it is, and the page is not read again.
    assert_eq!(page.titles("rows"), ["Item 1", "Item 2", "Item 3"]);
    page.nothing_sent();
}

#[test]
fn a_wrong_value_keeps_the_cell_open() {
    let mut page = Page::table();
    for (column, value, reason) in [
        (AMOUNT, json!("1,5"), "Enter a decimal number."),
        (AMOUNT, json!("1e3"), "Enter a decimal number."),
        (AMOUNT, json!("1.234"), "Use at most 2 decimal places."),
        (AMOUNT, json!("1001"), "Enter 1000 or less."),
        (DUE, json!("2026-02-30"), "Enter a real date as YYYY-MM-DD."),
        (TITLE, json!("x".repeat(21)), "Use 20 characters or fewer."),
        (STATUS, json!(" Done "), "Choose a value from the list."),
    ] {
        for by in ["enter", "leave"] {
            page.start(1, column);
            page.finish(value.clone(), by);
            assert_eq!(page.screen["cell"]["reason"], reason, "{value} {by}");
            assert_eq!(page.screen["cell"]["saving"], false);
            page.nothing_sent();
            page.event(json!({ "event": "cancel_cell" }));
            assert_eq!(page.screen["cell"], Value::Null);
        }
    }

    // What the server refuses is shown the same way.
    page.start(1, TITLE);
    page.finish(json!("Taken"), "enter");
    let patch = page.only("patch_row");
    let refusal = |column: u128| {
        json!({
            "error": "invalid_value", "column": id(column), "reason": "That value is already used."
        })
    };
    page.answer(&patch, 422, refusal(TITLE));
    assert_eq!(page.screen["cell"]["reason"], "That value is already used.");
    assert_eq!(page.titles("rows")[0], "Item 1");
    page.finish(json!("Taken"), "enter");
    let patch = page.only("patch_row");
    assert_eq!(page.screen["cell"]["reason"], Value::Null);
    page.answer(&patch, 422, refusal(CODE));
    assert_eq!(
        page.screen["cell"]["reason"],
        "Code: That value is already used."
    );
    page.finish(json!("Taken"), "enter");
    let patch = page.only("patch_row");
    page.answer(&patch, 0, Value::Null);
    assert_eq!(
        page.screen["cell"]["reason"],
        "The server could not be reached. Try again."
    );
    assert!(page.said().is_empty());
}

#[test]
fn a_required_field_cannot_be_emptied() {
    let mut page = Page::showing(
        json!({ "columns": [{ "column": id(CODE), "width": null }] }),
        rows_body(items(1..2), 1, vec![]),
    );
    page.start(1, CODE);
    page.finish(json!(""), "leave");
    assert_eq!(page.screen["cell"]["reason"], "This value is required.");
    page.nothing_sent();
}

#[test]
fn leaving_an_unchanged_cell_sends_nothing() {
    let mut page = Page::table();
    for (column, value) in [
        (AMOUNT, json!("4.00")),
        (AMOUNT, json!(" 4.0 ")),
        (DUE, json!("")),
        (DUE, Value::Null),
        (STATUS, json!("New")),
        (TITLE, json!("Item 1")),
    ] {
        for by in ["leave", "enter"] {
            page.start(1, column);
            assert_ne!(page.screen["cell"], Value::Null);
            page.finish(value.clone(), by);
            assert_eq!(page.screen["cell"], Value::Null, "{value}");
        }
    }
    page.nothing_sent();
    assert!(page.effects.is_empty());

    // A stored value the field no longer allows can be left as it is.
    let mut page = Page::showing(
        json!({}),
        rows_body(
            vec![saved(item(1), AMOUNT, json!("5000"), "b1", 2, "Ann")],
            1,
            vec![],
        ),
    );
    page.start(1, AMOUNT);
    page.finish(json!("5000"), "leave");
    assert_eq!(page.screen["cell"], Value::Null);
    page.nothing_sent();
}

#[test]
fn only_fields_for_the_cell_can_be_started() {
    let columns = [
        NOTES, LOCKED, OWNER, CUSTOMER, STAGE, WHEN, TAGS, SECRET, PRODUCT, TITLE, STATUS, AMOUNT,
        DUE, PAID,
    ];
    let mut page = Page::showing(
        json!({ "columns": columns.map(|column| json!({ "column": id(column), "width": null })) }),
        rows_body(items(1..2), 1, vec![]),
    );
    let mut editable = Vec::new();
    for column in columns {
        page.start(1, column);
        if page.screen["cell"] != Value::Null {
            editable.push(column);
            page.event(json!({ "event": "cancel_cell" }));
        }
    }
    assert_eq!(editable, [TITLE, STATUS, AMOUNT, DUE, PAID]);
    // Nor can a field the view doesn't show, or a row that isn't there.
    page.start(1, CODE);
    page.start(7, TITLE);
    assert_eq!(page.screen["cell"], Value::Null);
    page.finish(json!("x"), "enter");
    page.nothing_sent();

    page.start(1, PAID);
    page.finish(json!(false), "enter");
    let patch = page.only("patch_row");
    assert_eq!(
        patch.request["body"]["values"],
        json!({ id(PAID).to_string(): false })
    );
}

#[test]
fn another_cell_waits_for_the_one_being_saved() {
    let mut page = Page::table();
    page.start(1, TITLE);
    page.finish(json!("Renamed"), "leave");
    let patch = page.only("patch_row");
    page.start(1, AMOUNT);
    assert_eq!(page.screen["cell"]["column"], json!(id(TITLE)));
    let renamed = saved(item(1), TITLE, json!("Renamed"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(renamed, None));
    assert_eq!(page.screen["cell"]["column"], json!(id(AMOUNT)));
    page.finish(json!("5"), "enter");
    let patch = page.only("patch_row");
    assert_eq!(patch.request["body"]["version"], "b1");

    // Refused, it stays open and the other does not start.
    page.start(2, TITLE);
    page.answer(
        &patch,
        422,
        json!({ "error": "invalid_value", "column": id(AMOUNT), "reason": "Too little." }),
    );
    assert_eq!(page.screen["cell"]["column"], json!(id(AMOUNT)));
    assert_eq!(page.screen["cell"]["reason"], "Too little.");
    page.start(2, TITLE);
    assert_eq!(page.screen["cell"]["column"], json!(id(AMOUNT)));
    page.event(json!({ "event": "cancel_cell" }));
    page.start(2, TITLE);
    assert_eq!(page.screen["cell"]["row"], json!(item_id(2)));
    // One that was not changed makes way.
    page.start(3, TITLE);
    assert_eq!(page.screen["cell"]["row"], json!(item_id(3)));
    page.nothing_sent();
}

#[test]
fn a_stale_cell_takes_their_value() {
    let conflict = |by: &str| {
        let theirs = saved(item(1), AMOUNT, json!("9.00"), "b1", 2, by);
        item_body(theirs, Some("item_changed"))
    };
    for (by, said) in [
        (
            "Bob",
            "Bob saved this item meanwhile. Their value is shown.",
        ),
        (
            "",
            "Someone saved this item meanwhile. Their value is shown.",
        ),
    ] {
        let mut page = Page::table();
        page.start(1, AMOUNT);
        page.finish(json!("5"), "enter");
        let patch = page.only("patch_row");
        page.answer(&patch, 409, conflict(by));
        assert_eq!(page.screen["cell"], Value::Null);
        assert_eq!(page.value(1, AMOUNT), "9.00");
        assert_eq!(page.said(), [said]);
        page.nothing_sent();
        // The next change starts from their version.
        page.start(1, AMOUNT);
        page.finish(json!("5"), "enter");
        assert_eq!(page.only("patch_row").request["body"]["version"], "b1");
    }
}

#[test]
fn a_cell_keeps_the_version_it_was_opened_with() {
    let mut page = Page::table();
    page.start(1, AMOUNT);
    page.refresh();
    let query = page.only("run_query");
    let theirs = saved(item(1), AMOUNT, json!("9.00"), "b1", 2, "Bob");
    page.answer(&query, 200, rows_body(vec![theirs], 1, vec![]));
    // It stays open with what the person saw, so their save is told about Bob's.
    assert_eq!(page.screen["cell"]["value"], "4.00");
    page.finish(json!("5"), "enter");
    assert_eq!(page.only("patch_row").request["body"]["version"], "a1");
}

#[test]
fn an_edit_never_goes_back_to_older_values() {
    let mine = || saved(item(1), AMOUNT, json!("5.00"), "b1", 2, "Me");
    let edit = |page: &mut Page| {
        page.start(1, AMOUNT);
        page.finish(json!("5"), "enter");
        page.only("patch_row")
    };
    // The query ran before the save, and its answer comes after.
    let mut page = Page::table();
    page.refresh();
    let query = page.only("run_query");
    let patch = edit(&mut page);
    page.answer(&patch, 200, item_body(mine(), None));
    page.answer(&query, 200, rows_body(items(1..4), 3, vec![]));
    assert_eq!(page.value(1, AMOUNT), "5.00");
    assert_eq!(page.row(1)["version"], "b1");
    // Times are compared as moments: this one is before the save, though its text is not.
    page.refresh();
    let query = page.only("run_query");
    let mut old = item(1);
    old["modified"]["at"] = json!("2026-12-01T12:01:00.5+02:00");
    page.start(1, AMOUNT);
    page.finish(json!("6"), "enter");
    let patch = page.only("patch_row");
    let again = saved(item(1), AMOUNT, json!("6.00"), "c1", 3, "Me");
    page.answer(&patch, 200, item_body(again, None));
    page.answer(&query, 200, rows_body(vec![old], 1, vec![]));
    assert_eq!(page.value(1, AMOUNT), "6.00");
    // The next query counts again, whatever it says.
    page.refresh();
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(1..4), 3, vec![]));
    assert_eq!(page.value(1, AMOUNT), "4.00");

    // The query ran after the save and another one, and the save's answer comes last.
    let theirs = || saved(item(1), AMOUNT, json!("6.00"), "c1", 3, "Bob");
    let mut page = Page::table();
    let patch = edit(&mut page);
    page.refresh();
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(vec![theirs()], 1, vec![]));
    page.answer(&patch, 200, item_body(mine(), None));
    assert_eq!(page.value(1, AMOUNT), "6.00");
    assert_eq!(page.row(1)["version"], "c1");
    assert_eq!(page.screen["cell"], Value::Null);

    // The same with the save's answer first.
    let mut page = Page::table();
    let patch = edit(&mut page);
    page.refresh();
    let query = page.only("run_query");
    page.answer(&patch, 200, item_body(mine(), None));
    page.answer(&query, 200, rows_body(vec![theirs()], 1, vec![]));
    assert_eq!(page.value(1, AMOUNT), "6.00");
}

#[test]
fn changing_the_page_during_a_save_loses_nothing() {
    let start = || {
        let mut page = Page::table();
        page.start(1, AMOUNT);
        page.finish(json!("5"), "leave");
        let patch = page.only("patch_row");
        page.go_to(2);
        let query = page.only("run_query");
        page.answer(&query, 200, rows_body(items(51..53), 52, vec![]));
        assert_eq!(page.screen["cell"], Value::Null);
        (page, patch)
    };
    let (mut page, patch) = start();
    let mine = saved(item(1), AMOUNT, json!("5.00"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(mine, None));
    assert_eq!(page.titles("rows"), ["Item 51", "Item 52"]);
    assert_eq!(page.said(), ["The field was saved."]);
    page.nothing_sent();

    // Refused, the person is told, since the cell can't show it any more.
    let (mut page, patch) = start();
    page.answer(&patch, 503, Value::Null);
    assert_eq!(
        page.said(),
        ["Amount was not saved. The server could not do that. Try again."]
    );

    // So too when a refused value goes with its row.
    let mut page = Page::table();
    page.start(1, AMOUNT);
    page.finish(json!("many"), "leave");
    page.go_to(2);
    assert_eq!(page.screen["cell"]["reason"], "Enter a decimal number.");
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(51..53), 52, vec![]));
    assert_eq!(page.screen["cell"], Value::Null);
    assert_eq!(page.said(), ["Amount was not saved."]);

    // A cell that was only opened loses nothing when someone else deletes its row.
    let mut page = Page::table();
    page.start(1, AMOUNT);
    page.refresh();
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(2..4), 2, vec![]));
    assert_eq!(page.screen["cell"], Value::Null);
    assert!(page.said().is_empty());
    page.finish(json!("5"), "leave");
    page.nothing_sent();
}

#[test]
fn saves_of_one_row_go_one_at_a_time() {
    let mut page = Page::table();
    page.start(1, AMOUNT);
    page.finish(json!("5"), "enter");
    let first = page.only("patch_row");
    // The save goes on while the cell is gone, because the column was hidden.
    let columns = |page: &mut Page, columns: Value| {
        page.event(json!({
            "event": "edit_view", "name": null, "columns": columns, "chips": null, "kanban": null
        }));
    };
    columns(&mut page, json!([id(TITLE)]));
    assert_eq!(page.screen["cell"], Value::Null);
    page.start(1, TITLE);
    page.finish(json!("Renamed"), "enter");
    page.nothing_sent();
    assert_eq!(page.screen["cell"]["saving"], true);
    let five = saved(item(1), AMOUNT, json!("5.00"), "b1", 2, "Me");
    page.answer(&first, 200, item_body(five.clone(), None));
    let second = page.only("patch_row");
    assert_eq!(second.request["body"]["version"], "b1");
    assert_eq!(page.screen["cell"]["saving"], true);
    let renamed = saved(five, TITLE, json!("Renamed"), "c1", 3, "Me");
    page.answer(&second, 200, item_body(renamed, None));
    assert_eq!(page.screen["cell"], Value::Null);
    assert_eq!(page.titles("rows")[0], "Renamed");
}

#[test]
fn an_item_deleted_meanwhile_is_not_edited() {
    let mut page = Page::table();
    page.start(2, TITLE);
    page.finish(json!("Renamed"), "enter");
    let patch = page.only("patch_row");
    page.answer(&patch, 404, json!({ "error": "not_found" }));
    assert_eq!(page.screen["cell"], Value::Null);
    assert_eq!(
        page.said(),
        ["That item could not be found. It may have been deleted."]
    );
    let query = page.only("run_query");
    assert_eq!(query.window(), (0, 50));
    page.answer(&query, 200, rows_body(vec![item(1), item(3)], 2, vec![]));
    assert_eq!(page.titles("rows"), ["Item 1", "Item 3"]);
}

// Deleting.

#[test]
fn a_row_is_deleted_after_asking() {
    let mut page = Page::table();
    // An answer to a question that was not asked deletes nothing.
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    page.event(json!({ "event": "delete_row", "row": item_id(8) }));
    assert!(page.effects.is_empty());
    page.event(json!({ "event": "delete_row", "row": item_id(1) }));
    page.event(json!({ "event": "delete_row", "row": item_id(2) }));
    let ask = json!({ "effect": "ask", "question": "delete_row" });
    assert_eq!(page.effects, [ask.clone(), ask]);
    page.nothing_sent();
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    let delete = page.only("delete_row");
    assert_eq!(
        delete.request,
        json!({ "request": "delete_row", "id": item_id(2), "version": "a2" })
    );
    // The answer is used once, and the row is not deleted twice.
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    page.effects.clear();
    page.event(json!({ "event": "delete_row", "row": item_id(2) }));
    assert!(page.effects.is_empty());
    page.nothing_sent();

    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.titles("rows"), ["Item 1", "Item 3"]);
    assert_eq!(page.said(), ["The item was moved to the recycle bin."]);
    assert_eq!(page.only("run_query").window(), (0, 50));
}

#[test]
fn deleting_the_last_row_of_the_last_page_goes_back_one() {
    let mut page = Page::table();
    page.go_to(2);
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(51..52), 51, vec![]));
    page.event(json!({ "event": "delete_row", "row": item_id(51) }));
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    let delete = page.only("delete_row");
    // A newer query is out, but the answer still counts.
    page.refresh();
    let old = page.only("run_query");
    page.answer(&delete, 204, Value::Null);
    let query = page.only("run_query");
    assert_eq!(query.window(), (50, 50));
    page.answer(&old, 200, rows_body(items(51..52), 51, vec![]));
    assert_eq!(page.titles("rows"), Vec::<&str>::new());
    page.answer(&query, 200, rows_body(vec![], 50, vec![]));
    let last = page.only("run_query");
    assert_eq!(last.window(), (0, 50));
    page.answer(&last, 200, rows_body(items(1..51), 50, vec![]));
    assert_eq!(page.screen["page"], 1);
    assert_eq!(page.screen["pages"], 1);
}

#[test]
fn a_delete_waits_for_the_save_of_its_row() {
    let mut page = Page::table();
    page.start(1, AMOUNT);
    page.finish(json!("5"), "leave");
    let patch = page.only("patch_row");
    page.event(json!({ "event": "delete_row", "row": item_id(1) }));
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    page.nothing_sent();
    // The row is as good as gone, so nothing new starts in it.
    page.start(1, TITLE);
    let mine = saved(item(1), AMOUNT, json!("5.00"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(mine, None));
    assert_eq!(page.only("delete_row").request["version"], "b1");
    assert_eq!(page.screen["cell"], Value::Null);

    // Nor is a cell saved that was open before the delete.
    let mut page = Page::table();
    page.start(1, AMOUNT);
    page.event(json!({ "event": "delete_row", "row": item_id(1) }));
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    let delete = page.only("delete_row");
    page.finish(json!("5"), "leave");
    page.nothing_sent();
    page.answer(&delete, 204, Value::Null);
    page.only("run_query");
    assert_eq!(page.screen["cell"], Value::Null);
}

#[test]
fn a_refused_delete_keeps_the_row() {
    let theirs = saved(item(1), TITLE, json!("Theirs"), "b1", 2, "Bob");
    for (status, body, said, title) in [
        (
            409,
            item_body(theirs, Some("item_changed")),
            "Bob saved this item meanwhile. It was not deleted.",
            "Theirs",
        ),
        (
            403,
            json!({ "error": "forbidden" }),
            "The item was not deleted. You don’t have permission to do that.",
            "Item 1",
        ),
    ] {
        let mut page = Page::table();
        page.event(json!({ "event": "delete_row", "row": item_id(1) }));
        page.event(json!({ "event": "confirmed", "question": "delete_row" }));
        let delete = page.only("delete_row");
        page.answer(&delete, status, body);
        assert_eq!(page.titles("rows"), [title, "Item 2", "Item 3"]);
        assert_eq!(page.said(), [said]);
        page.nothing_sent();
    }
}

// Chips.

#[test]
fn chips_reads_one() {
    let mut done = item(2);
    done["values"][id(STATUS).to_string()] = json!("Done");
    let mut page = Page::showing(
        json!({ "mode": "chips", "pinned": [item_id(9)] }),
        rows_body(vec![item(1), done], 120, vec![item(9)]),
    );
    // One page, as in the table, and no more.
    page.nothing_sent();
    assert_eq!(page.screen["pages"], 3);
    // Without settings of its own, the first text labels a chip and the first choice colours it.
    assert_eq!(
        page.screen["chips"],
        json!({
            "label": id(TITLE), "colour": id(STATUS),
            "chips": [
                { "row": item_id(9), "label": "Item 9", "choice": "New", "colour": "#3355aa" },
                { "row": item_id(1), "label": "Item 1", "choice": "New", "colour": "#3355aa" },
                { "row": item_id(2), "label": "Item 2", "choice": "Done", "colour": "#338855" }
            ]
        })
    );
    page.event(json!({
        "event": "edit_view", "name": null, "columns": [id(TITLE)],
        "chips": { "label": id(AMOUNT), "colour": null }, "kanban": null
    }));
    assert_eq!(
        page.screen["chips"]["chips"][1],
        json!({ "row": item_id(1), "label": "4.00", "choice": null, "colour": null })
    );
    page.nothing_sent();
    page.go_to(2);
    assert_eq!(page.only("run_query").window(), (50, 50));
}

// Lanes.

#[test]
fn kanban_reads_every_page() {
    let mut page = Page::loading(
        json!({}),
        with(kanban(STATUS, &[]), json!({ "page_size": 25 })),
    );
    let first = page.only("run_query");
    assert_eq!(first.window(), (0, 200));
    page.answer(&first, 200, rows_body(items(1..201), 424, vec![item(900)]));
    let second = page.only("run_query");
    assert_eq!(second.window(), (200, 200));
    assert_eq!(page.screen["state"], "loading");
    page.answer(
        &second,
        200,
        rows_body(items(201..401), 424, vec![item(900)]),
    );
    let third = page.only("run_query");
    assert_eq!(third.window(), (400, 200));
    page.answer(
        &third,
        200,
        rows_body(items(401..425), 424, vec![item(900)]),
    );
    page.nothing_sent();
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.screen["lanes"]["lanes"][0]["total"], 425);
    assert_eq!(page.lane_of(900), "New");
    assert_eq!(page.screen["rows"], json!([]));
    assert_eq!(page.screen["pages"], 1);
    page.go_to(2);
    page.nothing_sent();

    // A failure part of the way keeps the cards already shown.
    page.refresh();
    let first = page.only("run_query");
    page.answer(&first, 200, rows_body(items(1..201), 425, vec![]));
    let second = page.only("run_query");
    page.answer(&second, 0, Value::Null);
    assert_eq!(page.screen["state"], "failed");
    assert_eq!(page.screen["lanes"]["lanes"][0]["total"], 425);
    page.nothing_sent();

    // A page with nothing on it ends the series, whatever the total says.
    page.refresh();
    let first = page.only("run_query");
    page.answer(&first, 200, rows_body(items(1..201), 425, vec![]));
    let second = page.only("run_query");
    page.answer(&second, 200, rows_body(vec![], 425, vec![]));
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.screen["lanes"]["lanes"][0]["total"], 200);
}

#[test]
fn a_change_stops_the_old_series() {
    let mut page = Page::loading(json!({}), kanban(STATUS, &[]));
    let first = page.only("run_query");
    page.answer(&first, 200, rows_body(items(1..201), 425, vec![]));
    let second = page.only("run_query");
    page.filter("Item 7");
    let filtered = page.only("run_query");
    assert_eq!(filtered.window(), (0, 200));
    page.answer(&second, 200, rows_body(items(201..401), 425, vec![]));
    page.nothing_sent();
    page.answer(&filtered, 200, rows_body(vec![item(7)], 1, vec![]));
    assert_eq!(page.cards()[0], (json!("New"), vec!["Item 7"]));

    // Back to the table, the lanes' rows are not all drawn while its page loads.
    let mut page = Page::showing(
        with(kanban(STATUS, &[]), json!({ "page_size": 25 })),
        rows_body(items(1..101), 100, vec![]),
    );
    page.event(json!({ "event": "set_mode", "mode": "table" }));
    assert_eq!(page.only("run_query").window(), (0, 25));
    assert_eq!(page.screen["lanes"], Value::Null);
    assert_eq!(page.titles("rows").len(), 25);
    assert_eq!(page.screen["pages"], 4);
    assert_eq!(page.screen["last"], 25);
}

#[test]
fn lanes_follow_the_view_then_the_field() {
    let status = |number: u128, value: Value| {
        saved(item(number), STATUS, value, &format!("a{number}"), 1, "Ann")
    };
    let rows = vec![
        status(1, json!("Working")),
        status(2, Value::Null),
        status(3, json!("Done")),
        status(4, json!("Removed")),
    ];
    let page = Page::showing(
        kanban(STATUS, &["Done", "Removed", "New"]),
        rows_body(rows, 4, vec![]),
    );
    let lanes: Vec<Value> = page.screen["lanes"]["lanes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lane| json!([lane["value"], lane["label"], lane["colour"], lane["total"]]))
        .collect();
    assert_eq!(
        lanes,
        [
            json!(["Done", "Done", "#338855", 1]),
            json!(["New", "New", "#3355aa", 0]),
            json!(["Working", "Working", null, 1]),
            json!([null, "No value", null, 2]),
        ]
    );
    assert_eq!(page.screen["lanes"]["column"], json!(id(STATUS)));
    assert_eq!(page.screen["lanes"]["movable"], true);
    assert_eq!(page.cards()[3].1, ["Item 2", "Item 4"]);

    // A view without a field to make lanes from, or with a hidden one, has none.
    let page = Page::showing(json!({ "mode": "kanban" }), rows_body(vec![], 0, vec![]));
    assert_eq!(page.screen["lanes"], Value::Null);
}

#[test]
fn a_lane_shows_fifty_cards_at_a_time() {
    let mut page = Page::showing(kanban(STATUS, &[]), rows_body(items(1..121), 120, vec![]));
    let shown = |page: &Page| page.cards()[0].1.len();
    assert_eq!(shown(&page), 50);
    let more = |lane: Value| json!({ "event": "more_cards", "lane": lane });
    page.event(more(json!("New")));
    assert_eq!(shown(&page), 100);
    page.event(more(json!("New")));
    page.event(more(json!("New")));
    page.event(more(Value::Null));
    assert_eq!(shown(&page), 120);
    assert_eq!(page.screen["lanes"]["lanes"][0]["total"], 120);
    page.nothing_sent();
    // Reading the same cards again keeps them, and a filter starts over.
    page.refresh();
    let query = page.only("run_query");
    page.answer(&query, 200, rows_body(items(1..121), 120, vec![]));
    assert_eq!(shown(&page), 120);
    page.filter("Item");
    assert_eq!(shown(&page), 50);
}

#[test]
fn a_dropped_card_moves_at_once() {
    let mut page = Page::lanes();
    page.drop_card(2, json!("Done"));
    assert_eq!(page.lane_of(2), "Done");
    let patch = page.only("patch_row");
    assert_eq!(
        patch.request,
        json!({
            "request": "patch_row", "id": item_id(2),
            "body": { "values": { id(STATUS).to_string(): "Done" }, "version": "a2" }
        })
    );
    let moved = saved(item(2), STATUS, json!("Done"), "b2", 2, "Me");
    page.answer(&patch, 200, item_body(moved, None));
    assert_eq!(page.lane_of(2), "Done");
    assert_eq!(page.said(), ["The card was moved."]);
    page.nothing_sent();

    page.drop_card(2, Value::Null);
    let patch = page.only("patch_row");
    assert_eq!(
        patch.request["body"],
        json!({ "values": { id(STATUS).to_string(): null }, "version": "b2" })
    );
}

#[test]
fn a_drop_that_changes_nothing_sends_nothing() {
    let removed = saved(item(4), STATUS, json!("Removed"), "a4", 1, "Ann");
    let empty = saved(item(5), STATUS, Value::Null, "a5", 1, "Ann");
    let mut page = Page::showing(
        kanban(STATUS, &[]),
        rows_body(vec![item(1), removed, empty], 3, vec![]),
    );
    page.drop_card(1, json!("New"));
    page.drop_card(4, Value::Null);
    page.drop_card(5, Value::Null);
    // Neither does a lane or a card that isn't there.
    page.drop_card(1, json!("Removed"));
    page.drop_card(8, json!("Done"));
    page.nothing_sent();
    assert_eq!(page.lane_of(1), "New");

    let mut page = Page::table();
    page.drop_card(1, json!("Done"));
    page.nothing_sent();
}

#[test]
fn read_only_lanes_refuse_a_drop() {
    let mut page = Page::showing(kanban(STAGE, &[]), rows_body(items(1..2), 1, vec![]));
    assert_eq!(page.screen["lanes"]["movable"], false);
    assert_eq!(page.screen["lanes"]["lanes"].as_array().unwrap().len(), 4);
    page.drop_card(1, json!("Done"));
    page.nothing_sent();
    assert_eq!(page.lane_of(1), Value::Null);
    assert!(page.effects.is_empty());
}

#[test]
fn a_refused_drop_returns_the_card() {
    let theirs = saved(item(1), STATUS, json!("Working"), "b1", 2, "Bob");
    for (status, body, said, lane) in [
        (
            422,
            json!({ "error": "invalid_value", "column": id(CODE), "reason": "A value is required." }),
            "The card was not moved. Code: A value is required.",
            "New",
        ),
        (
            422,
            json!({ "error": "invalid_value", "column": id(99), "reason": "A value is required." }),
            "The card was not moved. A value is required.",
            "New",
        ),
        (
            422,
            json!({ "error": "invalid_value" }),
            "The card was not moved. Check this item’s values.",
            "New",
        ),
        (
            401,
            json!({ "error": "not_signed_in" }),
            "The card was not moved. You were signed out. Sign in and try again.",
            "New",
        ),
        (
            409,
            item_body(theirs, Some("item_changed")),
            "Bob saved this item meanwhile. The card was returned to its current lane.",
            "Working",
        ),
    ] {
        let mut page = Page::lanes();
        page.drop_card(1, json!("Done"));
        let patch = page.only("patch_row");
        assert_eq!(page.lane_of(1), "Done");
        page.answer(&patch, status, body);
        assert_eq!(page.lane_of(1), lane);
        assert_eq!(page.said(), [said]);
        page.nothing_sent();
    }
}

#[test]
fn a_card_dropped_again_waits_for_the_first_drop() {
    let done = || saved(item(1), STATUS, json!("Done"), "b1", 2, "Me");
    let mut page = Page::lanes();
    page.drop_card(1, json!("Done"));
    let first = page.only("patch_row");
    page.drop_card(1, json!("Working"));
    page.drop_card(1, json!("New"));
    page.nothing_sent();
    assert_eq!(page.lane_of(1), "New");
    page.answer(&first, 200, item_body(done(), None));
    let second = page.only("patch_row");
    assert_eq!(
        second.request["body"],
        json!({ "values": { id(STATUS).to_string(): "New" }, "version": "b1" })
    );
    assert_eq!(page.lane_of(1), "New");

    // Back where the first drop put it, there is nothing left to send.
    let mut page = Page::lanes();
    page.drop_card(1, json!("Done"));
    let first = page.only("patch_row");
    page.drop_card(1, json!("New"));
    page.drop_card(1, json!("Done"));
    page.answer(&first, 200, item_body(done(), None));
    page.nothing_sent();
    assert_eq!(page.lane_of(1), "Done");
}

#[test]
fn a_card_dropped_while_the_lanes_load_stays_put() {
    let moved = || saved(item(1), STATUS, json!("Done"), "b1", 2, "Me");
    let mut page = Page::lanes();
    page.refresh();
    let first = page.only("run_query");
    page.answer(&first, 200, rows_body(items(1..201), 201, vec![]));
    let second = page.only("run_query");
    page.drop_card(1, json!("Done"));
    let patch = page.only("patch_row");
    page.answer(&patch, 200, item_body(moved(), None));
    assert_eq!(page.lane_of(1), "Done");
    let again = page.only("run_query");
    assert_eq!(again.window(), (0, 200));
    page.answer(&second, 200, rows_body(items(201..202), 201, vec![]));
    page.nothing_sent();
    assert_eq!(page.lane_of(1), "Done");
    let mut all = vec![moved()];
    all.extend(items(2..202));
    page.serve_to(&again, &all);
    page.serve(&all);
    assert_eq!(page.lane_of(1), "Done");
    assert_eq!(page.totals(), [200, 0, 1, 0]);

    // The same when the rows are here before the answer to the drop.
    let mut page = Page::lanes();
    page.refresh();
    let query = page.only("run_query");
    page.drop_card(1, json!("Done"));
    let patch = page.only("patch_row");
    page.answer(&query, 200, rows_body(items(1..4), 3, vec![]));
    assert_eq!(page.lane_of(1), "Done");
    page.answer(&patch, 200, item_body(moved(), None));
    assert_eq!(page.lane_of(1), "Done");
}

/// `all` with item `number` in the lane `lane` and at place `at`, as `by` saved it.
fn moved_to(all: &[Value], number: u128, lane: &str, at: usize, by: &str) -> Vec<Value> {
    let mut all = all.to_vec();
    let from = all
        .iter()
        .position(|row| row["id"] == json!(item_id(number)))
        .unwrap();
    let row = all.remove(from);
    let row = saved(row, STATUS, json!(lane), &format!("{by}{number}"), 2, by);
    all.insert(at, row);
    all
}

/// Lanes with these items on screen, being read again.
fn refreshing(all: &[Value]) -> Page {
    let mut page = Page::loading(json!({}), kanban(STATUS, &[]));
    page.serve(all);
    page.refresh();
    page
}

#[test]
fn a_card_moved_while_the_lanes_load_is_not_lost() {
    let all = items(1..426);
    // Any save puts its item first, so the windows still to come no longer have it.
    let after = moved_to(&all, 300, "Done", 0, "Me");
    let answer = || item_body(after[0].clone(), None);
    let drop_at_300 = || {
        let mut page = refreshing(&all);
        let first = page.only("run_query");
        page.serve_to(&first, &all);
        let second = page.only("run_query");
        page.drop_card(300, json!("Done"));
        let patch = page.only("patch_row");
        page.serve_to(&second, &after);
        (page, patch)
    };

    // The move is answered before the last window: the lanes are read from the start.
    let (mut page, patch) = drop_at_300();
    let third = page.only("run_query");
    page.answer(&patch, 200, answer());
    let again = page.only("run_query");
    assert_eq!(again.window(), (0, 200));
    page.serve_to(&third, &after);
    assert_eq!(page.lane_of(300), "Done");
    page.serve_to(&again, &after);
    page.serve(&after);
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.lane_of(300), "Done");
    assert_eq!(page.totals(), [424, 0, 1, 0]);

    // It is answered after it: the windows showed that something moved, so they were read again.
    let (mut page, patch) = drop_at_300();
    page.serve(&after);
    assert_eq!(page.screen["state"], "ready");
    page.answer(&patch, 200, answer());
    page.nothing_sent();
    assert_eq!(page.lane_of(300), "Done");
    assert_eq!(page.totals(), [424, 0, 1, 0]);

    // Had they missed the card without a sign of it, they are read again for the answer.
    let (mut page, patch) = drop_at_300();
    page.serve(&after[1..]);
    assert_eq!(page.totals(), [424, 0, 0, 0]);
    page.answer(&patch, 200, answer());
    assert_eq!(page.screen["state"], "loading");
    page.serve(&after);
    assert_eq!(page.lane_of(300), "Done");
    assert_eq!(page.totals(), [424, 0, 1, 0]);
}

#[test]
fn a_delete_while_the_lanes_load_starts_them_again() {
    let all = items(1..426);
    let mut page = refreshing(&all);
    let first = page.only("run_query");
    page.serve_to(&first, &all);
    let second = page.only("run_query");
    page.event(json!({ "event": "delete_row", "row": item_id(5) }));
    page.event(json!({ "event": "confirmed", "question": "delete_row" }));
    let delete = page.only("delete_row");
    page.answer(&delete, 204, Value::Null);
    let again = page.only("run_query");
    assert_eq!(again.window(), (0, 200));
    let mut after = all;
    after.remove(4);
    page.serve_to(&second, &after);
    page.serve_to(&again, &after);
    page.serve(&after);
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.totals(), [424, 0, 0, 0]);
}

#[test]
fn lanes_are_read_again_when_someone_else_changed_them() {
    let all = items(1..426);
    let edited = moved_to(&all, 300, "Done", 0, "Bob");
    let mut deleted = all.clone();
    deleted.remove(4);
    for (after, totals) in [(edited, [424, 0, 1, 0]), (deleted, [424, 0, 0, 0])] {
        let mut page = refreshing(&all);
        page.serve_changing(&all, &after);
        // The cards of before stay until a whole reading is in.
        assert_eq!(page.screen["state"], "loading");
        assert_eq!(page.totals(), [425, 0, 0, 0]);
        assert_eq!(page.sent[0].window(), (0, 200));
        page.serve(&after);
        assert_eq!(page.screen["state"], "ready");
        assert_eq!(page.totals(), totals);
    }
}

#[test]
fn lanes_are_read_again_three_times_at_most() {
    let mut all = items(1..426);
    let mut page = refreshing(&all);
    for _ in 0..4 {
        assert_eq!(page.screen["state"], "loading");
        // Someone saves the last item while this goes on.
        let mut after = all.clone();
        let last = after.pop().unwrap();
        after.insert(0, last);
        page.serve_changing(&all, &after);
        all = after;
    }
    // Now what was read is shown: one item came twice and shows once, and one was missed.
    page.nothing_sent();
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.totals(), [424, 0, 0, 0]);
    // Refresh starts over.
    page.refresh();
    page.serve(&all);
    assert_eq!(page.totals(), [425, 0, 0, 0]);
}

#[test]
fn a_card_just_moved_outlasts_the_limit() {
    let all = items(1..426);
    let mut page = refreshing(&all);
    page.serve(&all);
    page.drop_card(300, json!("Done"));
    let patch = page.only("patch_row");
    // The view is sorted, say, so the card keeps its place.
    let stored = moved_to(&all, 300, "Done", 299, "Me");
    page.answer(&patch, 200, item_body(stored[299].clone(), None));
    page.nothing_sent();
    page.refresh();
    let front = moved_to(&stored, 300, "Done", 0, "Me");
    for _ in 0..4 {
        page.serve_changing(&stored, &front);
    }
    page.nothing_sent();
    assert_eq!(page.screen["state"], "ready");
    assert_eq!(page.lane_of(300), "Done");
    assert_eq!(page.totals(), [424, 0, 1, 0]);
    // A whole reading without it is believed.
    page.refresh();
    page.serve(&all[..299]);
    assert_eq!(page.totals(), [299, 0, 0, 0]);

    // A view opened meanwhile keeps it too, once it was seen there.
    let mut page = refreshing(&all);
    page.serve(&all);
    page.drop_card(300, json!("Done"));
    let patch = page.only("patch_row");
    page.answer(&patch, 200, item_body(stored[299].clone(), None));
    page.filter("Item");
    let mut early = stored.clone();
    let card = early.remove(299);
    early.insert(0, card);
    page.serve_changing(&early, &stored[1..]);
    for _ in 0..3 {
        page.serve_changing(&stored, &front);
    }
    page.nothing_sent();
    assert_eq!(page.lane_of(300), "Done");
}
