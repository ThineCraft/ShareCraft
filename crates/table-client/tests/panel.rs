//! The item panel, tested through the JSON the page and the client exchange.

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
const CODE: u128 = 12;
const AMOUNT: u128 = 13;
const STATUS: u128 = 14;
const SECRET: u128 = 15;
const LOCKED: u128 = 16;
const OWNER: u128 = 17;
const TAGS: u128 = 18;
const PAID: u128 = 19;
const PRODUCT: u128 = 21;
const SECRET_PART: u128 = 22;
const ADDRESS: u128 = 23;
/// The repeating group, and the one that every item has once.
const LINES: u128 = 3;
const DELIVERY: u128 = 4;
/// A repeating group under each line, and its field.
const PARTS: u128 = 5;
const PART: u128 = 24;
/// Item `n` has the identifier `ITEM + n`, and its line `m` has `LINE + m`.
const ITEM: u128 = 1000;
const LINE: u128 = 2000;

const TYPE_CHANGED: &str =
    "This list’s fields have changed. Copy what you typed, then reload the page.";

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn s(value: u128) -> String {
    id(value).to_string()
}

fn with(mut value: Value, changes: Value) -> Value {
    for (key, change) in changes.as_object().unwrap() {
        value[key] = change.clone();
    }
    value
}

fn stamp(minute: u32, name: &str) -> Value {
    json!({ "at": format!("2026-12-01T10:{minute:02}:00Z"), "by": { "id": "x", "name": name } })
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
    let text = json!({ "kind": "text", "multiline": false, "max_length": 20 });
    let choice = |multiple: bool| {
        json!({
            "kind": "choice", "multiple": multiple,
            "choices": [{ "value": " New", "colour": null }, { "value": "Done", "colour": null }]
        })
    };
    let hidden = json!({ "hidden": true });
    json!({
        "id": id(1), "version": 7, "chain": [],
        "root": {
            "id": id(2), "name": "Item", "repeating": false,
            "fields": [
                field(TITLE, "Title", text.clone(), json!({})),
                field(CODE, "Code", text.clone(), json!({ "required": true })),
                field(
                    AMOUNT, "Amount",
                    json!({ "kind": "number", "decimals": 2, "min": null, "max": "1000" }),
                    json!({ "default": "5" })
                ),
                field(STATUS, "Status", choice(false), json!({})),
                field(SECRET, "Secret", text.clone(), hidden.clone()),
                field(LOCKED, "Locked", text.clone(), json!({ "read_only": true })),
                field(
                    OWNER, "Owner",
                    json!({ "kind": "person", "multiple": false, "groups": false }), json!({})
                ),
                field(TAGS, "Tags", choice(true), json!({})),
                field(PAID, "Paid", json!({ "kind": "yes_no", "default": true }), json!({}))
            ],
            "groups": [
                {
                    "id": id(LINES), "name": "Lines", "repeating": true,
                    "fields": [
                        field(PRODUCT, "Product", text.clone(), json!({ "required": true })),
                        field(SECRET_PART, "Part", text.clone(), hidden)
                    ],
                    "groups": []
                },
                {
                    "id": id(DELIVERY), "name": "Delivery", "repeating": false,
                    "fields": [field(ADDRESS, "Address", text, json!({}))], "groups": []
                }
            ]
        }
    })
}

/// Line `number` as the server stores it.
fn line(number: u128, product: &str) -> Value {
    json!({
        "id": id(LINE + number),
        "values": { s(PRODUCT): product, s(SECRET_PART): "p" }, "groups": {}
    })
}

/// Item `number` as a query answers it, last saved by Ann in minute 1.
fn item(number: u128) -> Value {
    json!({
        "id": id(ITEM + number), "version": format!("a{number}"),
        "type": { "id": id(1), "version": 7 },
        "values": {
            s(TITLE): format!("Item {number}"), s(CODE): "C", s(AMOUNT): "4.00", s(STATUS): null,
            s(SECRET): "hush", s(LOCKED): "fixed", s(OWNER): null, s(TAGS): null, s(PAID): false
        },
        "groups": {},
        "created": stamp(0, "Ann"), "modified": stamp(1, "Ann")
    })
}

/// Item `number` with two lines and a delivery, as its own route answers it.
fn whole(number: u128) -> Value {
    with(
        item(number),
        json!({ "groups": {
            s(LINES): [line(1, "Chair"), line(2, "Desk")],
            s(DELIVERY): [{ "id": id(2900), "values": { s(ADDRESS): "Here" }, "groups": {} }]
        } }),
    )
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
    item["values"][s(column)] = value;
    item["version"] = json!(version);
    item["modified"] = stamp(minute, by);
    item
}

/// The item a server makes of a save: the body's values and entries, with identifiers.
fn stored(body: &Value, number: u128, version: &str, minute: u32) -> Value {
    let mut item = saved(item(number), TITLE, json!("x"), version, minute, "Me");
    item["values"] = body["values"].clone();
    // A default is written out like any other number.
    if item["values"][s(AMOUNT)] == "5" {
        item["values"][s(AMOUNT)] = json!("5.00");
    }
    item["groups"] = body["groups"].clone();
    give_ids(&mut item["groups"], &mut 3000);
    item
}

/// Gives an identifier to each entry without one, also in groups under entries.
fn give_ids(groups: &mut Value, next: &mut u128) {
    for group in groups.as_object_mut().unwrap().values_mut() {
        for entry in group.as_array_mut().unwrap() {
            if entry["id"].is_null() {
                entry["id"] = json!(id(*next));
                *next += 1;
            }
            give_ids(&mut entry["groups"], next);
        }
    }
}

/// The same type, with parts under each line.
fn with_parts() -> Value {
    let mut nested = resolved();
    let text = json!({ "kind": "text", "multiline": false, "max_length": 20 });
    nested["root"]["groups"][0]["groups"] = json!([{
        "id": id(PARTS), "name": "Parts", "repeating": true,
        "fields": [field(PART, "Part name", text, json!({}))], "groups": []
    }]);
    nested
}

/// The same item under a newer version of the list's type.
fn newer_type(mut item: Value) -> Value {
    item["type"]["version"] = json!(8);
    item
}

/// The body of an item route.
fn item_body(mut item: Value, error: Option<&str>) -> Value {
    let version = item["version"].take();
    item.as_object_mut().unwrap().remove("version");
    let mut body = json!({ "item": item, "version": version });
    if let Some(error) = error {
        body["error"] = json!(error);
    }
    body
}

fn rows_body(items: Vec<Value>, total: u64) -> Value {
    json!({ "items": items, "total": total, "pinned": [], "dropped": 0 })
}

fn refused(column: u128, reason: &str) -> Value {
    json!({ "error": "invalid_value", "column": id(column), "reason": reason })
}

#[derive(Clone, Debug)]
struct Sent {
    number: u64,
    request: Value,
}

/// The page: it passes events in, keeps the last screen, and collects what it is told to do.
struct Page {
    table: Table,
    panel: Value,
    rows: Value,
    sent: Vec<Sent>,
    effects: Vec<Value>,
}

impl Page {
    /// A page with items 1 to 3 in a table.
    fn new(can: Value) -> Self {
        Self::of(resolved(), can)
    }

    /// The same for a list of another type.
    fn of(resolved: Value, can: Value) -> Self {
        let config = json!({
            "resolved": resolved,
            "can": with(json!({ "add": true, "edit": true, "delete": true, "manage": false }), can),
            "today": "2026-12-11"
        });
        let mut page = Self {
            table: Table::from_json(&config.to_string()).unwrap(),
            panel: Value::Null,
            rows: Value::Null,
            sent: Vec::new(),
            effects: Vec::new(),
        };
        page.event(json!({ "event": "started", "remembered": null }));
        let views = page.only("load_views");
        page.answer(
            &views,
            200,
            json!({ "shared": [], "personal": [], "default_view": null, "views_version": 0 }),
        );
        page.reloaded(vec![item(1), item(2), item(3)], 3);
        page.effects.clear();
        page
    }

    /// The same with item 1 open in the panel.
    fn open() -> Self {
        let mut page = Self::new(json!({}));
        page.open_row(1);
        page.loaded(whole(1));
        page
    }

    /// The same with a new item in the panel that can be saved.
    fn adding() -> Self {
        let mut page = Self::new(json!({}));
        page.event(json!({ "event": "new_row" }));
        page.typed(CODE, "N");
        page
    }

    fn event(&mut self, mut event: Value) {
        event["new_id"] = json!(id(9000));
        let update: Value =
            serde_json::from_str(&self.table.handle_text(&event.to_string())).unwrap();
        if !update["screen"].is_null() {
            self.panel = update["screen"]["panel"].clone();
            self.rows = update["screen"]["rows"].clone();
        }
        for effect in update["effects"].as_array().unwrap() {
            if effect["effect"] == "send" {
                self.sent.push(Sent {
                    number: effect["number"].as_u64().unwrap(),
                    request: effect["request"].clone(),
                });
            } else {
                self.effects.push(effect.clone());
            }
        }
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

    fn open_row(&mut self, row: u128) {
        self.event(json!({ "event": "open_row", "row": id(ITEM + row) }));
    }

    /// Answers the request for the item in the panel.
    fn loaded(&mut self, item: Value) {
        let get = self.only("get_row");
        self.answer(&get, 200, item_body(item, None));
    }

    /// Answers the query that is out.
    fn reloaded(&mut self, items: Vec<Value>, total: u64) {
        let query = self.only("run_query");
        self.answer(&query, 200, rows_body(items, total));
    }

    /// Adds an entry at the end of a group and returns its key.
    fn add(&mut self, group: u128, parent: &Value, column: u128, text: &str) -> Value {
        self.event(json!({ "event": "add_entry", "group": id(group), "parent": parent }));
        let lines = self.lines();
        let entries = if parent.is_null() {
            lines
        } else {
            let line = lines.iter().find(|line| line["key"] == *parent).unwrap();
            line["groups"][0]["entries"].as_array().unwrap()
        };
        let key = entries.last().unwrap()["key"].clone();
        self.typed_at(key.clone(), column, text);
        key
    }

    fn set_at(&mut self, entry: Value, column: u128, value: Value) {
        self.event(json!({
            "event": "set_value", "place": { "entry": entry, "column": id(column) }, "value": value
        }));
    }

    fn typed_at(&mut self, entry: Value, column: u128, text: &str) {
        self.event(json!({
            "event": "set_typed", "place": { "entry": entry, "column": id(column) }, "text": text
        }));
    }

    fn typed(&mut self, column: u128, text: &str) {
        self.typed_at(Value::Null, column, text);
    }

    fn save(&mut self) {
        self.event(json!({ "event": "save_panel" }));
    }

    /// Presses Save and returns the request, which must be the only one.
    fn saving(&mut self) -> Sent {
        self.save();
        self.only("save_row")
    }

    fn close(&mut self) {
        self.event(json!({ "event": "close_panel" }));
    }

    fn reload(&mut self) {
        self.event(json!({ "event": "reload_panel" }));
    }

    fn confirm(&mut self, question: &str) {
        self.event(json!({ "event": "confirmed", "question": question }));
    }

    fn patch_title(&mut self, value: &str) -> Sent {
        self.event(json!({ "event": "start_cell", "row": id(ITEM + 1), "column": id(TITLE) }));
        self.event(json!({ "event": "finish_cell", "value": value, "by": "enter" }));
        self.only("patch_row")
    }

    fn effects(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.effects)
    }

    fn asked_to_discard(&mut self) {
        assert_eq!(
            self.effects(),
            [json!({ "effect": "ask", "question": "discard" })]
        );
    }

    /// The field of the item itself.
    fn field(&self, column: u128) -> &Value {
        find(&self.panel["form"]["fields"], column)
    }

    fn value(&self, column: u128) -> &Value {
        &self.field(column)["value"]
    }

    fn lines(&self) -> &Vec<Value> {
        self.panel["form"]["groups"][0]["entries"]
            .as_array()
            .unwrap()
    }

    fn products(&self) -> Vec<&str> {
        self.lines()
            .iter()
            .map(|line| {
                find(&line["fields"], PRODUCT)["value"]
                    .as_str()
                    .unwrap_or("")
            })
            .collect()
    }
}

fn find(fields: &Value, column: u128) -> &Value {
    fields
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["column"]["id"] == json!(id(column)))
        .unwrap()
}

fn say(text: &str) -> Value {
    json!({ "effect": "say", "text": text })
}

fn focus(entry: Value, column: u128) -> Value {
    json!({
        "effect": "focus", "target": { "field": { "entry": entry, "column": id(column) } }
    })
}

// Opening.

#[test]
fn a_row_opens_with_its_title_first() {
    let mut page = Page::new(json!({}));
    assert_eq!(page.panel, Value::Null);
    page.open_row(1);
    let get = page.only("get_row");
    assert_eq!(get.request["id"], json!(id(ITEM + 1)));
    assert_eq!(page.panel["row"], json!(id(ITEM + 1)));
    assert_eq!(page.panel["heading"], "Edit item");
    assert_eq!(page.panel["title"], "Item 1");
    assert_eq!(page.panel["form"], Value::Null);
    let revision = page.panel["revision"].as_u64().unwrap();
    // The same row again asks for nothing.
    page.open_row(1);
    page.nothing_sent();

    page.answer(&get, 200, item_body(whole(1), None));
    assert_eq!(page.value(TITLE), "Item 1");
    assert_eq!(page.products(), ["Chair", "Desk"]);
    assert!(page.panel["revision"].as_u64().unwrap() > revision);
    for (name, expected) in [
        ("read_only", json!(false)),
        ("saving", json!(false)),
        ("dirty", json!(false)),
        ("message", Value::Null),
        ("conflict", Value::Null),
    ] {
        assert_eq!(page.panel[name], expected, "{name}");
    }
    page.open_row(1);
    page.nothing_sent();
    // A row that is not on screen can't be opened.
    page.open_row(8);
    page.nothing_sent();
    assert_eq!(page.panel["title"], "Item 1");
}

#[test]
fn flags_show_under_their_fields() {
    let mut page = Page::new(json!({}));
    page.open_row(1);
    let get = page.only("get_row");
    let mut body = item_body(whole(1), None);
    body["flags"] = json!([
        { "column": id(AMOUNT), "reason": "unconverted", "old": "n/a" },
        { "column": id(CODE), "reason": "required", "old": null },
        { "column": id(TITLE), "reason": "unique", "old": null },
        { "column": id(9999), "reason": "required", "old": null }
    ]);
    page.answer(&get, 200, body);
    assert_eq!(
        page.panel["flags"],
        json!([
            { "column": id(AMOUNT), "text": "The old value ‘n/a’ could not become Number. Enter a value." },
            { "column": id(CODE), "text": "A value is now required." },
            { "column": id(TITLE), "text": "This value is also used by another item." }
        ])
    );
    // The same item read again, with its flags cleared, shows none.
    page.reload();
    page.loaded(whole(1));
    assert_eq!(page.panel["flags"], json!([]));
}

#[test]
fn a_row_that_cannot_be_read_says_why() {
    let mut page = Page::new(json!({}));
    page.open_row(1);
    let get = page.only("get_row");
    page.answer(&get, 0, Value::Null);
    assert_eq!(
        page.panel["message"],
        "The server could not be reached. Try again."
    );
    assert_eq!(page.panel["form"], Value::Null);
    page.save();
    page.nothing_sent();
    page.reload();
    page.loaded(whole(1));
    assert_eq!(page.value(TITLE), "Item 1");
    assert_eq!(page.panel["message"], Value::Null);

    // Opening the row again works too, and one that is gone closes the panel.
    page.open_row(2);
    let get = page.only("get_row");
    page.answer(&get, 503, Value::Null);
    page.open_row(2);
    let get = page.only("get_row");
    page.answer(&get, 404, json!({ "error": "not_found" }));
    assert_eq!(page.panel, Value::Null);
    page.only("run_query");
    assert_eq!(
        page.effects(),
        [say(
            "That item could not be found. It may have been deleted."
        )]
    );
}

#[test]
fn a_row_answer_after_closing_is_ignored() {
    let mut page = Page::new(json!({}));
    page.open_row(1);
    let first = page.only("get_row");
    page.close();
    assert_eq!(page.panel, Value::Null);
    page.answer(&first, 200, item_body(whole(1), None));
    assert_eq!(page.panel, Value::Null);

    page.open_row(1);
    let first = page.only("get_row");
    page.open_row(2);
    let second = page.only("get_row");
    page.answer(&second, 200, item_body(whole(2), None));
    page.answer(&first, 200, item_body(whole(1), None));
    assert_eq!(page.value(TITLE), "Item 2");
    page.nothing_sent();
}

#[test]
fn viewers_get_a_read_only_panel() {
    let mut page = Page::new(json!({ "add": false, "edit": false, "delete": false }));
    page.event(json!({ "event": "new_row" }));
    assert_eq!(page.panel, Value::Null);
    page.open_row(1);
    page.loaded(whole(1));
    assert_eq!(page.panel["heading"], "Item");
    assert_eq!(page.panel["read_only"], true);
    assert_eq!(page.value(TITLE), "Item 1");
    page.typed(TITLE, "Mine");
    page.set_at(Value::Null, PAID, json!(true));
    page.event(json!({ "event": "add_entry", "group": id(LINES), "parent": null }));
    page.event(json!({ "event": "remove_entry", "key": s(LINE + 1) }));
    page.save();
    page.event(json!({ "event": "delete_panel_row" }));
    page.nothing_sent();
    assert!(page.effects().is_empty());
    assert_eq!(page.value(TITLE), "Item 1");
    assert_eq!(page.products(), ["Chair", "Desk"]);
    page.close();
    assert_eq!(page.panel, Value::Null);

    // Someone who may only add gets a form for a new item.
    let mut page = Page::new(json!({ "edit": false }));
    page.event(json!({ "event": "new_row" }));
    assert_eq!(page.panel["read_only"], false);
}

#[test]
fn defaults_fill_a_new_item() {
    let mut page = Page::new(json!({}));
    page.event(json!({ "event": "new_row" }));
    page.nothing_sent();
    assert_eq!(page.panel["row"], Value::Null);
    assert_eq!(page.panel["heading"], "New item");
    assert_eq!(page.panel["title"], "");
    assert_eq!(page.value(AMOUNT), "5");
    assert_eq!(page.value(PAID), true);
    assert_eq!(page.value(TITLE), &Value::Null);
    assert_eq!(page.panel["dirty"], false);
    page.typed(CODE, "N");
    page.event(json!({ "event": "add_entry", "group": id(LINES), "parent": null }));
    page.typed_at(json!("new:2"), PRODUCT, "Lamp");
    let save = page.saving();
    assert_eq!(
        save.request,
        json!({
            "request": "save_row", "id": null,
            "body": {
                "type_version": 7,
                "values": {
                    s(TITLE): null, s(CODE): "N", s(AMOUNT): "5", s(STATUS): null,
                    s(SECRET): null, s(LOCKED): null, s(OWNER): null, s(TAGS): null, s(PAID): true
                },
                "groups": {
                    s(LINES): [{
                        "values": { s(PRODUCT): "Lamp", s(SECRET_PART): null }, "groups": {}
                    }],
                    s(DELIVERY): [{ "values": { s(ADDRESS): null }, "groups": {} }]
                }
            }
        })
    );
}

// Typing.

#[test]
fn typing_keeps_the_revision() {
    let mut page = Page::open();
    let revision = page.panel["revision"].clone();
    page.typed(AMOUNT, "1,5");
    assert_eq!(page.field(AMOUNT)["error"], "Enter a decimal number.");
    assert_eq!(page.value(AMOUNT), "1,5");
    assert_eq!(page.panel["dirty"], true);
    page.typed(AMOUNT, " 12 ");
    assert_eq!(page.field(AMOUNT)["error"], Value::Null);
    assert_eq!(page.value(AMOUNT), "12.00");
    page.typed(CODE, "");
    assert_eq!(page.field(CODE)["error"], "This value is required.");
    page.typed(CODE, "D");
    assert_eq!(page.field(CODE)["error"], Value::Null);
    page.set_at(Value::Null, OWNER, json!({ "id": id(70), "name": "Bo" }));
    page.typed_at(json!(s(LINE + 2)), PRODUCT, "Bed");
    assert_eq!(page.products(), ["Chair", "Bed"]);
    assert_eq!(page.panel["revision"], revision);
    page.nothing_sent();
}

#[test]
fn a_choice_is_not_trimmed() {
    let mut page = Page::open();
    page.set_at(Value::Null, STATUS, json!(" New"));
    assert_eq!(page.value(STATUS), " New");
    assert_eq!(page.field(STATUS)["error"], Value::Null);
    page.set_at(Value::Null, STATUS, json!("New"));
    assert_eq!(page.field(STATUS)["error"], "Choose a value from the list.");
}

#[test]
fn undoing_a_change_makes_the_panel_clean() {
    let mut page = Page::open();
    page.typed(TITLE, "Other");
    assert_eq!(page.panel["dirty"], true);
    page.typed(TITLE, "Item 1");
    assert_eq!(page.panel["dirty"], false);
    page.typed(AMOUNT, "4");
    assert_eq!(page.panel["dirty"], false);
    page.set_at(Value::Null, TAGS, json!(["Done"]));
    assert_eq!(page.panel["dirty"], true);
    page.set_at(Value::Null, TAGS, json!([]));
    assert_eq!(page.panel["dirty"], false);
    page.close();
    assert_eq!(page.panel, Value::Null);
    assert!(page.effects().is_empty());
}

#[test]
fn hidden_and_read_only_fields_stay_as_they_are() {
    let mut page = Page::open();
    page.typed(SECRET, "told");
    page.typed(LOCKED, "open");
    assert_eq!(page.panel["dirty"], false);
    assert_eq!(page.field(SECRET)["uses"]["hidden"], true);
    assert_eq!(page.field(LOCKED)["uses"]["read_only"], true);
    page.typed(TITLE, "Other");
    let body = page.saving().request["body"].clone();
    assert_eq!(body["values"][s(SECRET)], "hush");
    assert_eq!(body["values"][s(LOCKED)], "fixed");
    assert_eq!(body["groups"][s(LINES)][1]["values"][s(SECRET_PART)], "p");
    assert_eq!(body["version"], "a1");
    assert_eq!(body["type_version"], 7);
    assert_eq!(body.as_object().unwrap().len(), 4);
}

#[test]
fn a_save_that_meets_a_changed_type_keeps_what_was_typed() {
    let mut page = Page::open();
    page.typed(TITLE, "Typed");
    let save = page.saving();
    assert_eq!(save.request["body"]["type_version"], 7);
    // The type is now version 8 and has lost the Amount field.
    let mut newer = resolved();
    newer["version"] = json!(8);
    let fields = newer["root"]["fields"].as_array_mut().unwrap();
    fields.retain(|field| field["column"]["id"] != json!(id(AMOUNT)));
    page.answer(
        &save,
        409,
        json!({ "error": "type_changed", "resolved": newer }),
    );
    assert_eq!(
        page.panel["message"],
        "The columns of this list changed. Check the fields and save again."
    );
    assert_eq!(page.value(TITLE), "Typed");
    assert_eq!(page.panel["dirty"], true);
    assert!(
        page.panel["form"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .all(|field| field["column"]["id"] != json!(id(AMOUNT)))
    );
    // Saving again names the new version.
    let again = page.saving();
    assert_eq!(again.request["body"]["type_version"], 8);
    assert_eq!(again.request["body"]["values"][s(TITLE)], "Typed");
}

#[test]
fn entries_are_added_moved_and_removed() {
    let mut page = Page::open();
    let mut revision = page.panel["revision"].as_u64().unwrap();
    let mut grown = |page: &Page, by: u64| {
        let now = page.panel["revision"].as_u64().unwrap();
        assert_eq!(now - revision, by);
        revision = now;
    };
    page.event(json!({ "event": "add_entry", "group": id(LINES), "parent": null }));
    grown(&page, 1);
    let key = page.lines()[2]["key"].clone();
    page.typed_at(key.clone(), PRODUCT, "Lamp");
    grown(&page, 0);
    page.event(json!({ "event": "move_entry", "key": key, "to": 0 }));
    grown(&page, 1);
    assert_eq!(page.products(), ["Lamp", "Chair", "Desk"]);
    page.event(json!({ "event": "move_entry", "key": key, "to": 0 }));
    grown(&page, 0);
    page.event(json!({ "event": "remove_entry", "key": key }));
    grown(&page, 1);
    assert_eq!(page.products(), ["Chair", "Desk"]);
    assert_eq!(page.panel["dirty"], false);
    assert!(page.effects().is_empty());

    page.event(json!({ "event": "add_entry", "group": id(DELIVERY), "parent": null }));
    grown(&page, 0);
    assert_eq!(page.panel["message"], "This group holds only one entry.");
}

// Checks before a save.

#[test]
fn required_stops_the_save() {
    let mut page = Page::new(json!({}));
    page.event(json!({ "event": "new_row" }));
    page.save();
    page.nothing_sent();
    assert_eq!(page.field(CODE)["error"], "This value is required.");
    assert_eq!(page.effects(), [focus(Value::Null, CODE)]);
    assert_eq!(page.panel["saving"], false);
    page.typed(CODE, "N");
    assert_eq!(page.field(CODE)["error"], Value::Null);
    page.saving();
}

#[test]
fn a_wrong_value_in_the_third_entry_takes_the_focus() {
    let mut page = Page::open();
    page.event(json!({ "event": "add_entry", "group": id(LINES), "parent": null }));
    let key = page.lines()[2]["key"].clone();
    page.save();
    page.nothing_sent();
    assert_eq!(page.effects(), [focus(key, PRODUCT)]);
    let error =
        |page: &Page, line: usize| find(&page.lines()[line]["fields"], PRODUCT)["error"].clone();
    assert_eq!(error(&page, 2), "This value is required.");
    assert_eq!(error(&page, 0), Value::Null);
}

#[test]
fn too_many_entries_are_told_for_the_panel() {
    let lines = |count: u128| -> Vec<Value> { (0..count).map(|n| line(n, "Nail")).collect() };
    let mut many = whole(1);
    many["groups"][s(LINES)] = json!(lines(1001));
    let mut page = Page::new(json!({}));
    page.open_row(1);
    page.loaded(many);
    page.save();
    page.nothing_sent();
    assert_eq!(
        page.panel["message"],
        "This group may have at most 1,000 entries in one item."
    );
    page.event(json!({ "event": "remove_entry", "key": s(LINE) }));
    assert_eq!(page.panel["message"], Value::Null);
    page.saving();

    // A group that the item has once, stored twice.
    let mut twice = whole(2);
    let delivery = twice["groups"][s(DELIVERY)][0].clone();
    let other = with(delivery.clone(), json!({ "id": id(2901) }));
    twice["groups"][s(DELIVERY)] = json!([delivery, other]);
    let mut page = Page::new(json!({}));
    page.open_row(2);
    page.loaded(twice);
    page.save();
    page.nothing_sent();
    assert_eq!(page.panel["message"], "This group holds only one entry.");
}

// Moving on.

#[test]
fn switching_rows_with_changes_asks() {
    let mut page = Page::open();
    page.open_row(2);
    assert!(page.effects().is_empty());
    page.loaded(whole(2));
    assert_eq!(page.value(TITLE), "Item 2");

    page.typed(TITLE, "Mine");
    page.open_row(3);
    page.asked_to_discard();
    page.nothing_sent();
    // Without an answer everything stays.
    assert_eq!(page.value(TITLE), "Mine");
    page.close();
    page.asked_to_discard();
    page.event(json!({ "event": "new_row" }));
    page.asked_to_discard();
    page.open_row(3);
    page.asked_to_discard();
    page.confirm("discard");
    page.loaded(whole(3));
    assert_eq!(page.value(TITLE), "Item 3");
    // The answer counts once.
    page.typed(TITLE, "Mine");
    page.confirm("discard");
    assert_eq!(page.value(TITLE), "Mine");
    page.close();
    page.confirm("discard");
    assert_eq!(page.panel, Value::Null);
}

#[test]
fn the_panel_stays_while_the_rows_change() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    page.event(json!({ "event": "cycle_sort", "column": id(TITLE) }));
    page.reloaded(vec![item(2)], 60);
    page.event(json!({ "event": "go_to_page", "page": 2 }));
    page.reloaded(vec![item(3)], 60);
    page.event(json!({ "event": "set_mode", "mode": "chips" }));
    page.reloaded(vec![], 0);
    assert_eq!(page.value(TITLE), "Mine");
    assert_eq!(page.panel["dirty"], true);
}

// Saving.

#[test]
fn saving_twice_makes_one_item() {
    let mut page = Page::adding();
    let save = page.saving();
    assert_eq!(page.panel["saving"], true);
    page.save();
    page.save();
    page.nothing_sent();
    let made = stored(&save.request["body"], 4, "n1", 2);
    page.answer(&save, 201, item_body(made.clone(), None));
    assert_eq!(page.panel, Value::Null);
    page.save();
    page.reloaded(vec![made, item(1)], 2);
    page.save();
    page.nothing_sent();
}

#[test]
fn a_save_closes_and_highlights() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    assert_eq!(save.request["id"], json!(id(ITEM + 1)));
    let mine = stored(&save.request["body"], 1, "b1", 2);
    page.answer(&save, 200, item_body(mine.clone(), None));
    assert_eq!(page.panel, Value::Null);
    // The row has the new value before the rows are read again.
    assert_eq!(page.rows["rows"][0]["title"], "Mine");
    assert_eq!(page.rows["rows"][0]["version"], "b1");
    assert!(page.effects().is_empty());
    page.reloaded(vec![mine, item(2), item(3)], 3);
    assert_eq!(
        page.effects(),
        [
            json!({ "effect": "highlight", "row": id(ITEM + 1) }),
            say("The item was saved."),
        ]
    );
}

#[test]
fn a_saved_row_outside_the_filters_says_so() {
    for (items, total, said) in [
        (
            vec![item(2)],
            1,
            "Saved. This item isn’t in the current view.",
        ),
        // It may be on another page, so no more is said than is known.
        (
            vec![item(2), item(3)],
            90,
            "Saved. This item isn’t on this page.",
        ),
    ] {
        let mut page = Page::open();
        page.typed(TITLE, "Mine");
        let save = page.saving();
        let mine = stored(&save.request["body"], 1, "b1", 2);
        page.answer(&save, 200, item_body(mine, None));
        assert!(page.effects().is_empty());
        page.reloaded(items, total);
        assert_eq!(page.effects(), [say(said)]);
    }

    // When the rows can't be read, only the save is known.
    let mut page = Page::open();
    let save = page.saving();
    page.answer(&save, 200, item_body(whole(1), None));
    let query = page.only("run_query");
    page.answer(&query, 503, Value::Null);
    assert_eq!(page.effects(), [say("The item was saved.")]);
}

#[test]
fn another_row_waits_for_the_save() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.open_row(2);
    page.nothing_sent();
    assert!(page.effects().is_empty());
    let mine = stored(&save.request["body"], 1, "b1", 2);
    page.answer(&save, 200, item_body(mine, None));
    assert_eq!(page.panel["title"], "Item 2");
    assert_eq!(page.sent.len(), 2);
    page.sent
        .retain(|sent| sent.request["request"] == "get_row");
    page.loaded(whole(2));
    assert_eq!(page.value(TITLE), "Item 2");

    // After a refusal it does not open.
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.open_row(3);
    page.answer(&save, 422, refused(TITLE, "That value is already used."));
    page.nothing_sent();
    assert_eq!(page.value(TITLE), "Mine");
}

#[test]
fn typing_during_a_save_is_kept() {
    let mut page = Page::adding();
    let save = page.saving();
    page.typed(TITLE, "Later");
    let made = stored(&save.request["body"], 4, "n1", 2);
    page.answer(&save, 201, item_body(made.clone(), None));
    assert_eq!(page.value(TITLE), "Later");
    assert_eq!(page.panel["row"], json!(id(ITEM + 4)));
    assert_eq!(page.panel["dirty"], true);
    assert_eq!(
        page.panel["message"],
        "The item was saved, but not what you typed after that. Save again to keep it."
    );
    page.reloaded(vec![made], 1);
    let again = page.saving();
    assert_eq!(again.request["id"], json!(id(ITEM + 4)));
    assert_eq!(again.request["body"]["version"], "n1");
    assert_eq!(again.request["body"]["values"][s(TITLE)], "Later");

    // Someone who may only add can't save it again.
    let mut page = Page::new(json!({ "edit": false }));
    page.event(json!({ "event": "new_row" }));
    page.typed(CODE, "N");
    let save = page.saving();
    page.typed(TITLE, "Later");
    let made = stored(&save.request["body"], 4, "n1", 2);
    page.answer(&save, 201, item_body(made, None));
    assert_eq!(
        page.panel["message"],
        "The item was saved, but not what you typed after that. You don’t have permission to \
         change it now."
    );
    assert_eq!(page.panel["read_only"], true);
    assert_eq!(page.value(TITLE), "Later");
    page.close();
    page.asked_to_discard();
}

#[test]
fn new_entries_are_saved_again_as_the_same() {
    let mut page = Page::of(with_parts(), json!({}));
    page.open_row(1);
    page.loaded(whole(1));
    let lamp = page.add(LINES, &Value::Null, PRODUCT, "Lamp");
    let vase = page.add(LINES, &Value::Null, PRODUCT, "Vase");
    page.add(PARTS, &lamp, PART, "Bulb");
    let shade = page.add(PARTS, &lamp, PART, "Shade");
    let save = page.saving();
    let sent = &save.request["body"]["groups"][s(LINES)];
    assert_eq!(sent[2]["id"], Value::Null);
    assert_eq!(sent[2]["groups"][s(PARTS)].as_array().unwrap().len(), 2);

    // While that is out, entries are moved, removed and added.
    page.event(json!({ "event": "move_entry", "key": lamp, "to": 0 }));
    page.event(json!({ "event": "move_entry", "key": shade, "to": 0 }));
    page.event(json!({ "event": "remove_entry", "key": vase }));
    page.add(LINES, &Value::Null, PRODUCT, "Rug");
    let mine = stored(&save.request["body"], 1, "b1", 2);
    let line = mine["groups"][s(LINES)][2].clone();
    let parts = &line["groups"][s(PARTS)];
    page.answer(&save, 200, item_body(mine.clone(), None));
    assert_eq!(page.products(), ["Lamp", "Chair", "Desk", "Rug"]);
    // The keys stay, because the page has drawn the entries with them.
    assert_eq!(page.lines()[0]["key"], lamp);
    page.reloaded(vec![mine.clone()], 1);

    let again = page.saving();
    let sent = &again.request["body"]["groups"][s(LINES)];
    assert!(line["id"].is_string());
    assert_eq!(sent[0]["id"], line["id"]);
    assert_eq!(sent[0]["groups"][s(PARTS)][0]["id"], parts[1]["id"]);
    assert_eq!(sent[0]["groups"][s(PARTS)][1]["id"], parts[0]["id"]);
    assert_eq!(sent[1]["id"], s(LINE + 1));
    assert_eq!(sent[2]["id"], s(LINE + 2));
    assert_eq!(sent[3]["id"], Value::Null);

    page.answer(
        &again,
        200,
        item_body(stored(&again.request["body"], 1, "c1", 3), None),
    );
    assert_eq!(page.panel, Value::Null);
}

#[test]
fn undoing_what_was_typed_during_a_save_makes_the_panel_clean() {
    let mut page = Page::adding();
    page.add(LINES, &Value::Null, PRODUCT, "Lamp");
    let save = page.saving();
    page.typed(TITLE, "Later");
    let made = stored(&save.request["body"], 4, "n1", 2);
    page.answer(&save, 201, item_body(made, None));
    assert_eq!(page.panel["dirty"], true);
    page.typed(TITLE, "");
    assert_eq!(page.panel["dirty"], false);
}

/// Every kind of field, without a default and with one: what is entered, and what the server
/// makes of it.
#[test]
fn what_the_server_writes_differently_is_not_lost() {
    const FIELD: u128 = 30;
    let choices = json!([{ "value": " New", "colour": null }, { "value": "Done", "colour": null }]);
    let person = |number: u128, name: &str| json!({ "id": id(number), "name": name });
    let target =
        |number: u128, name: &str| json!({ "id": id(number), "list": id(80), "shown": name });
    let typed = |text: &str| json!({ "event": "set_typed", "text": text });
    let set = |value: Value| json!({ "event": "set_value", "value": value });
    // The kind, a default, something entered, and how the default and the entered are stored.
    let kinds = [
        (
            json!({ "kind": "text", "multiline": true, "max_length": 50 }),
            json!("Draft "),
            typed(" two\nlines "),
            json!("Draft "),
            json!(" two\nlines "),
        ),
        (
            json!({ "kind": "number", "decimals": 2, "min": null, "max": null }),
            json!("5"),
            typed(" +07.5 "),
            json!("5.00"),
            json!("7.50"),
        ),
        (
            json!({ "kind": "number", "decimals": null, "min": null, "max": null }),
            json!("05.0"),
            typed("-0"),
            json!("5"),
            json!("0"),
        ),
        (
            json!({ "kind": "currency", "code": "EUR", "decimals": 2 }),
            json!("1"),
            typed(".5"),
            json!("1.00"),
            json!("0.50"),
        ),
        (
            json!({ "kind": "date", "time": false }),
            json!("2026-01-01"),
            typed(" 2026-02-28 "),
            json!("2026-01-01"),
            json!("2026-02-28"),
        ),
        (
            json!({ "kind": "date", "time": true }),
            json!("2026-01-01T02:00:00+02:00"),
            typed("2026-02-28T10:00:00.5-04:00"),
            json!("2026-01-01T00:00:00Z"),
            json!("2026-02-28T14:00:00Z"),
        ),
        (
            json!({ "kind": "yes_no", "default": false }),
            json!(true),
            set(json!(false)),
            json!(true),
            json!(false),
        ),
        (
            json!({ "kind": "choice", "multiple": false, "choices": choices }),
            json!("Done"),
            set(json!(" New")),
            json!("Done"),
            json!(" New"),
        ),
        (
            json!({ "kind": "choice", "multiple": true, "choices": choices }),
            json!(["Done"]),
            set(json!(["Done", " New"])),
            json!(["Done"]),
            json!(["Done", " New"]),
        ),
        (
            json!({ "kind": "person", "multiple": false, "groups": false }),
            person(70, "Bo"),
            set(person(71, "Cy")),
            person(70, "Bo Smith"),
            person(71, "Cy Smith"),
        ),
        (
            json!({ "kind": "person", "multiple": true, "groups": false }),
            json!([person(70, "Bo")]),
            set(json!([person(71, "Cy"), person(70, "Bo")])),
            json!([person(70, "Bo Smith")]),
            json!([person(71, "Cy Smith"), person(70, "Bo Smith")]),
        ),
        (
            json!({ "kind": "lookup", "list": id(80), "shown": id(81) }),
            target(90, "Chair"),
            set(target(91, "Desk")),
            target(90, "Red chair"),
            target(91, "Red desk"),
        ),
    ];
    for (kind, default, entered, default_stored, entered_stored) in kinds {
        let none = if kind["kind"] == "yes_no" {
            json!(false)
        } else {
            Value::Null
        };
        // Yes/No has no empty state, so the server keeps its default there.
        let emptied_stored = if kind["kind"] == "yes_no" {
            &default_stored
        } else {
            &none
        };
        let emptied = Some(set(Value::Null));
        for (default, entered, expected) in [
            (Value::Null, None, &none),
            (Value::Null, Some(entered.clone()), &entered_stored),
            (Value::Null, emptied.clone(), &none),
            (default.clone(), None, &default_stored),
            (default.clone(), Some(entered), &entered_stored),
            (default, emptied, emptied_stored),
        ] {
            let mut resolved = resolved();
            resolved["root"]["fields"]
                .as_array_mut()
                .unwrap()
                .push(field(
                    FIELD,
                    "Field",
                    kind.clone(),
                    json!({ "default": default }),
                ));
            let mut page = Page::of(resolved, json!({}));
            page.event(json!({ "event": "new_row" }));
            page.typed(CODE, "N");
            if let Some(event) = &entered {
                let place = json!({ "entry": null, "column": id(FIELD) });
                page.event(with(event.clone(), json!({ "place": place })));
                assert_eq!(page.field(FIELD)["error"], Value::Null, "{kind} {event}");
            }
            let save = page.saving();
            let made = stored(&save.request["body"], 4, "n1", 2);
            let made = saved(made, FIELD, expected.clone(), "n1", 2, "Me");
            page.answer(&save, 201, item_body(made, None));
            assert_eq!(page.panel, Value::Null, "{kind} {entered:?}");
        }
    }
}

#[test]
fn an_emptied_field_with_a_default_is_empty_when_opened_again() {
    let mut page = Page::open();
    page.typed(AMOUNT, "");
    let save = page.saving();
    assert_eq!(
        save.request["body"]["values"].get(s(AMOUNT)),
        Some(&Value::Null)
    );
    let empty = saved(whole(1), AMOUNT, Value::Null, "b1", 2, "Me");
    page.answer(&save, 200, item_body(empty.clone(), None));
    assert_eq!(page.panel, Value::Null);
    page.reloaded(vec![empty.clone()], 1);
    page.open_row(1);
    page.loaded(empty);
    assert_eq!(page.value(AMOUNT), &Value::Null);
}

/// The server fills in a hidden field that holds null, in an entry too. Nobody typed there, so that
/// is no reason for a warning or a conflict, and the next save sends what was filled in.
#[test]
fn defaults_put_in_hidden_fields_are_what_was_saved() {
    for lost in [false, true] {
        let mut page = Page::new(json!({}));
        page.open_row(1);
        let mut empty = whole(1);
        empty["values"][s(SECRET)] = Value::Null;
        empty["groups"][s(LINES)][0]["values"][s(SECRET_PART)] = Value::Null;
        page.loaded(empty);
        page.typed(TITLE, "Mine");
        let save = page.saving();
        assert_eq!(save.request["body"]["values"][s(SECRET)], Value::Null);
        let mut mine = stored(&save.request["body"], 1, "b1", 2);
        mine["values"][s(SECRET)] = json!("filled");
        mine["groups"][s(LINES)][0]["values"][s(SECRET_PART)] = json!("filled too");
        if !lost {
            page.answer(&save, 200, item_body(mine, None));
            assert_eq!(page.panel, Value::Null);
            continue;
        }
        page.answer(&save, 0, Value::Null);
        page.typed(TITLE, "Mine too");
        let save = page.saving();
        page.answer(&save, 409, item_body(mine, Some("item_changed")));
        assert_eq!(page.panel["conflict"], Value::Null);
        let body = page.only("save_row").request["body"].clone();
        assert_eq!(body["values"][s(SECRET)], "filled");
        let line = &body["groups"][s(LINES)][0]["values"];
        assert_eq!(line[s(SECRET_PART)], "filled too");
    }
}

/// A default that comes back is not what was saved, so the person is told.
#[test]
fn a_default_put_back_is_not_what_was_saved() {
    let mut page = Page::open();
    page.typed(AMOUNT, "");
    let save = page.saving();
    let put_back = saved(whole(1), AMOUNT, json!("5.00"), "b1", 2, "Me");
    page.answer(&save, 200, item_body(put_back, None));
    let message = page.panel["message"].as_str().unwrap_or_default();
    assert!(message.contains(": Amount."), "{:?}", page.panel);
}

// Refusals.

#[test]
fn a_conflict_keeps_what_was_typed() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    let theirs = saved(whole(1), TITLE, json!("Theirs"), "b1", 2, "Bob");
    page.answer(&save, 409, item_body(theirs, Some("item_changed")));
    assert_eq!(
        page.panel["conflict"],
        "Bob saved this item meanwhile. Reload takes their version and drops what you typed."
    );
    assert_eq!(page.panel["saving"], false);
    assert_eq!(page.value(TITLE), "Mine");
    assert_eq!(page.rows["rows"][0]["title"], "Theirs");
    // Their version is not overwritten.
    page.save();
    page.nothing_sent();
    assert_eq!(page.value(TITLE), "Mine");

    page.reload();
    page.asked_to_discard();
    page.nothing_sent();
    page.confirm("discard");
    // What was typed stays until the item is here.
    assert_eq!(page.value(TITLE), "Mine");
    let get = page.only("get_row");
    page.answer(&get, 0, Value::Null);
    assert_eq!(page.value(TITLE), "Mine");
    assert_ne!(page.panel["conflict"], Value::Null);
    page.reload();
    page.confirm("discard");
    let newest = saved(whole(1), TITLE, json!("Newest"), "c1", 3, "Bob");
    page.loaded(newest);
    assert_eq!(page.value(TITLE), "Newest");
    assert_eq!(page.panel["conflict"], Value::Null);
    assert_eq!(page.panel["message"], Value::Null);
    assert_eq!(page.panel["dirty"], false);
    page.typed(TITLE, "Mine");
    assert_eq!(page.saving().request["body"]["version"], "c1");
}

#[test]
fn a_conflict_without_changes_shows_their_version() {
    let mut page = Page::open();
    let revision = page.panel["revision"].as_u64().unwrap();
    let save = page.saving();
    let theirs = saved(whole(1), TITLE, json!("Theirs"), "b1", 2, "Bob");
    page.answer(&save, 409, item_body(theirs, Some("item_changed")));
    assert_eq!(page.value(TITLE), "Theirs");
    assert!(page.panel["revision"].as_u64().unwrap() > revision);
    assert_eq!(page.panel["conflict"], Value::Null);
    assert_eq!(
        page.panel["message"],
        "Bob saved this item meanwhile. Their version is shown."
    );
    assert_eq!(page.panel["dirty"], false);
    assert_eq!(page.saving().request["body"]["version"], "b1");
}

#[test]
fn typing_during_a_reload_is_kept() {
    let mut page = Page::open();
    page.reload();
    page.typed(TITLE, "Mine");
    page.loaded(saved(whole(1), AMOUNT, json!("9.00"), "b1", 2, "Bob"));
    assert_eq!(page.value(TITLE), "Mine");
    assert_eq!(page.panel["dirty"], true);
}

#[test]
fn a_server_reason_lands_on_its_field() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.answer(&save, 422, refused(TITLE, "That value is already used."));
    assert_eq!(page.field(TITLE)["error"], "That value is already used.");
    assert_eq!(page.panel["message"], Value::Null);
    assert_eq!(page.value(TITLE), "Mine");
    assert_eq!(page.effects(), [focus(Value::Null, TITLE)]);
    page.typed(TITLE, "Mine too");
    assert_eq!(page.field(TITLE)["error"], Value::Null);

    // A field of a group the item has once is found too.
    let save = page.saving();
    page.answer(&save, 422, refused(ADDRESS, "No such place."));
    assert_eq!(page.effects(), [focus(Value::Null, ADDRESS)]);

    // Where the person can't change the field, or it could be one of several, the panel says it.
    for (column, message) in [
        (LOCKED, "Locked: Wrong."),
        (SECRET, "Secret: Wrong."),
        (PRODUCT, "Product: Wrong."),
        (LINES, "Wrong."),
        (0, "Wrong."),
    ] {
        let save = page.saving();
        page.answer(&save, 422, refused(column, "Wrong."));
        assert_eq!(page.panel["message"], message);
        assert!(page.effects().is_empty());
        assert_eq!(page.panel["saving"], false);
    }
    // With one entry left there is no doubt.
    page.event(json!({ "event": "remove_entry", "key": s(LINE + 1) }));
    let save = page.saving();
    page.answer(&save, 422, refused(PRODUCT, "Wrong."));
    assert_eq!(page.effects(), [focus(json!(s(LINE + 2)), PRODUCT)]);
    assert_eq!(page.panel["message"], Value::Null);
}

#[test]
fn a_reason_is_not_put_beside_a_retyped_value() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.typed(TITLE, "Else");
    page.answer(&save, 422, refused(TITLE, "That value is already used."));
    assert_eq!(page.field(TITLE)["error"], Value::Null);
    assert_eq!(page.panel["message"], "Title: That value is already used.");
    assert!(page.effects().is_empty());

    // One entry is left, but the refused value may have been in the other.
    let save = page.saving();
    page.event(json!({ "event": "remove_entry", "key": s(LINE + 1) }));
    page.answer(&save, 422, refused(PRODUCT, "Wrong."));
    assert_eq!(page.panel["message"], "Product: Wrong.");
    assert_eq!(
        find(&page.lines()[0]["fields"], PRODUCT)["error"],
        Value::Null
    );

    // The form that was sent had nothing wrong, so what is wrong now was typed since.
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.typed_at(json!(s(LINE + 2)), PRODUCT, "");
    page.answer(&save, 422, refused(PRODUCT, "Wrong."));
    assert_eq!(page.panel["message"], "Product: Wrong.");
    assert!(page.effects().is_empty());
}

#[test]
fn other_refusals_keep_everything() {
    for (status, error, message) in [
        (403, "forbidden", "You don’t have permission to do that."),
        (413, "too_large", "That is too large."),
    ] {
        let mut page = Page::adding();
        let save = page.saving();
        page.answer(&save, status, json!({ "error": error }));
        assert_eq!(page.panel["message"], message);
        assert_eq!(page.value(CODE), "N");
        assert_eq!(page.panel["dirty"], true);
        page.saving();
        assert_eq!(page.panel["message"], Value::Null);
    }
}

// Answers that never came.

#[test]
fn a_lost_answer_for_a_new_item_warns() {
    for status in [0, 502] {
        let mut page = Page::adding();
        let save = page.saving();
        page.answer(&save, status, Value::Null);
        assert_eq!(
            page.panel["message"],
            "The server didn’t answer. The item may have been saved: check the list before you save again."
        );
        assert_eq!(page.panel["dirty"], true);
        page.reloaded(vec![item(1)], 1);
        let again = page.saving();
        assert_eq!(again.request["id"], Value::Null);
        let made = stored(&again.request["body"], 4, "n1", 2);
        page.answer(&again, 201, item_body(made, None));
        assert_eq!(page.panel, Value::Null);
    }
}

#[test]
fn a_lost_answer_is_kept_when_the_fields_change() {
    let mut page = Page::adding();
    let save = page.saving();
    page.answer(&save, 0, Value::Null);
    let warning = "The server didn’t answer. The item may have been saved: check the list before you save again.";
    assert_eq!(page.panel["message"], warning);
    page.reloaded(vec![item(1)], 1);
    let patch = page.patch_title("Cell");
    let after = newer_type(saved(whole(1), TITLE, json!("Cell"), "b1", 2, "Me"));
    page.answer(&patch, 200, item_body(after, None));
    assert_eq!(page.panel["message"], format!("{warning} {TYPE_CHANGED}"));
}

/// A page whose save of item 1 as "Mine", with a third line, got no answer; and that item as the
/// server stored it.
fn lost() -> (Page, Value) {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    // The server leaves an emptied field empty, though it has a default, and writes out the value
    // of a person anew.
    page.typed(AMOUNT, "");
    page.set_at(Value::Null, OWNER, json!({ "id": id(70), "name": "Bo" }));
    page.event(json!({ "event": "add_entry", "group": id(LINES), "parent": null }));
    let key = page.lines()[2]["key"].clone();
    page.typed_at(key, PRODUCT, "Lamp");
    let save = page.saving();
    let mut mine = stored(&save.request["body"], 1, "b1", 2);
    mine["values"][s(OWNER)]["name"] = json!("Bo Smith");
    page.answer(&save, 0, Value::Null);
    assert_eq!(
        page.panel["message"],
        "The server could not be reached. Try again."
    );
    assert_eq!(page.value(TITLE), "Mine");
    page.nothing_sent();
    (page, mine)
}

#[test]
fn our_own_save_is_not_a_conflict() {
    let (mut page, mine) = lost();
    let save = page.saving();
    assert_eq!(save.request["body"]["version"], "a1");
    page.answer(&save, 409, item_body(mine.clone(), Some("item_changed")));
    assert_eq!(page.panel, Value::Null);
    page.reloaded(vec![mine], 1);
    assert_eq!(page.effects().len(), 2);

    // What was typed after the lost save is stored on top of it.
    let (mut page, mine) = lost();
    page.typed(TITLE, "Mine too");
    let save = page.saving();
    let third = mine["groups"][s(LINES)][2]["id"].clone();
    assert!(third.is_string());
    page.answer(&save, 409, item_body(mine, Some("item_changed")));
    assert_eq!(page.panel["conflict"], Value::Null);
    let again = page.only("save_row");
    assert_eq!(again.request["body"]["version"], "b1");
    assert_eq!(again.request["body"]["values"][s(TITLE)], "Mine too");
    // The third line is the one that the lost save made.
    assert_eq!(again.request["body"]["groups"][s(LINES)][2]["id"], third);

    // Someone else's values are a conflict as ever.
    let (mut page, mine) = lost();
    let save = page.saving();
    let theirs = saved(mine, CODE, json!("Z"), "c1", 3, "Bob");
    page.answer(&save, 409, item_body(theirs, Some("item_changed")));
    assert!(page.panel["conflict"].is_string());
    assert_eq!(page.value(TITLE), "Mine");
    page.nothing_sent();
}

#[test]
fn hidden_values_changed_after_a_lost_save_are_not_put_back() {
    // Typed before the next save, or while that one is out.
    for during in [false, true] {
        let (mut page, mut mine) = lost();
        mine["values"][s(SECRET)] = json!("new hush");
        mine["values"][s(LOCKED)] = json!("new fixed");
        mine["groups"][s(LINES)][1]["values"][s(SECRET_PART)] = json!("q");
        let revision = page.panel["revision"].as_u64().unwrap();
        if !during {
            page.typed(TITLE, "Mine too");
        }
        let save = page.saving();
        if during {
            page.typed(TITLE, "Mine too");
        }
        page.answer(&save, 409, item_body(mine.clone(), Some("item_changed")));
        if during {
            page.reloaded(vec![mine], 1);
            page.save();
        }
        let body = page.only("save_row").request["body"].clone();
        assert_eq!(body["version"], "b1");
        assert_eq!(body["values"][s(TITLE)], "Mine too");
        assert_eq!(body["values"][s(SECRET)], "new hush");
        assert_eq!(body["values"][s(LOCKED)], "new fixed");
        assert_eq!(body["groups"][s(LINES)][1]["values"][s(SECRET_PART)], "q");
        // The read-only value is on screen, so it is drawn again.
        assert_eq!(page.value(LOCKED), "new fixed");
        assert!(page.panel["revision"].as_u64().unwrap() > revision);
    }
}

#[test]
fn the_same_values_by_someone_else_are_a_conflict() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    let same = stored(&save.request["body"], 1, "b1", 2);
    page.answer(&save, 409, item_body(same, Some("item_changed")));
    assert!(page.panel["conflict"].is_string());
}

// A list whose fields changed.

#[test]
fn opened_on_a_changed_type() {
    let mut page = Page::new(json!({}));
    page.open_row(1);
    page.loaded(newer_type(whole(1)));
    assert_eq!(page.panel["message"], TYPE_CHANGED);
    assert_eq!(page.value(TITLE), "Item 1");
    page.typed(TITLE, "Mine");
    page.save();
    page.nothing_sent();
    assert_eq!(page.panel["message"], TYPE_CHANGED);
    assert_eq!(page.value(TITLE), "Mine");
    page.close();
    page.asked_to_discard();
    page.confirm("discard");
    // The page knows now, so a new item can't be saved with the old fields either.
    page.event(json!({ "event": "new_row" }));
    page.typed(CODE, "N");
    page.save();
    page.nothing_sent();
    assert_eq!(page.panel["message"], TYPE_CHANGED);

    let mut page = Page::new(json!({ "edit": false }));
    page.open_row(1);
    page.loaded(newer_type(whole(1)));
    assert_eq!(
        page.panel["message"],
        "This list’s fields have changed. Reload the page to see them."
    );
}

#[test]
fn a_conflict_with_a_changed_type() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    let theirs = newer_type(saved(whole(1), TITLE, json!("Theirs"), "b1", 2, "Bob"));
    page.answer(&save, 409, item_body(theirs.clone(), Some("item_changed")));
    assert!(page.panel["conflict"].as_str().unwrap().starts_with("Bob"));
    assert_eq!(page.panel["message"], TYPE_CHANGED);
    assert_eq!(page.value(TITLE), "Mine");
    page.reload();
    page.confirm("discard");
    page.loaded(theirs);
    assert_eq!(page.value(TITLE), "Theirs");
    assert_eq!(page.panel["conflict"], Value::Null);
    assert_eq!(page.panel["message"], TYPE_CHANGED);
    page.typed(TITLE, "Mine");
    page.save();
    page.nothing_sent();
}

#[test]
fn a_save_that_met_a_changed_type() {
    // A new item and an existing one: the title's field was removed meanwhile. When that was done
    // in a parent type, the version of the list's own type is still the same.
    for (new, newer) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut page = if new { Page::adding() } else { Page::open() };
        page.typed(TITLE, "Mine");
        let save = page.saving();
        let number = if new { 4 } else { 1 };
        let mut made = stored(&save.request["body"], number, "b1", 2);
        if newer {
            made = newer_type(made);
        }
        if new {
            made["values"].as_object_mut().unwrap().remove(&s(TITLE));
        } else {
            made["values"][s(TITLE)] = json!("Item 1");
        }
        page.open_row(2);
        page.answer(
            &save,
            if new { 201 } else { 200 },
            item_body(made.clone(), None),
        );
        assert_eq!(
            page.panel["message"],
            "The item was saved, but this list’s fields have changed, so some values may not have \
             been saved: Title. Copy what you typed, then reload the page."
        );
        assert_eq!(page.panel["row"], json!(id(ITEM + number)));
        assert_eq!(page.value(TITLE), "Mine");
        assert_eq!(page.value(CODE), if new { "N" } else { "C" });
        assert_eq!(page.panel["dirty"], true);
        page.reloaded(vec![made, item(2)], 2);
        // Nothing says plainly that it was saved.
        assert!(page.effects().is_empty());
        page.save();
        page.nothing_sent();
        page.close();
        page.asked_to_discard();
        page.confirm("discard");
        assert_eq!(page.panel, Value::Null);
    }
}

#[test]
fn a_changed_type_that_lost_nothing_closes_without_asking() {
    let mut page = Page::adding();
    let save = page.saving();
    let made = newer_type(stored(&save.request["body"], 4, "n1", 2));
    page.answer(&save, 201, item_body(made, None));
    assert_eq!(
        page.panel["message"],
        "The item was saved, but this list’s fields have changed, so some values may not have \
         been saved. Copy what you typed, then reload the page."
    );
    assert_eq!(page.panel["dirty"], false);
    page.typed(TITLE, "More");
    assert_eq!(page.panel["dirty"], true);
    page.typed(TITLE, "");
    page.close();
    assert_eq!(page.panel, Value::Null);
}

#[test]
fn an_older_type_version_is_no_change() {
    // The server answers a save that changed nothing with the item as it was last saved, but under
    // the type as it is now: the page's own version when the type has not changed, so nothing is
    // said. (An item read under an older type still says nothing.)
    for change in [false, true] {
        let mut page = Page::new(json!({}));
        page.open_row(1);
        let mut old = whole(1);
        old["type"]["version"] = json!(6);
        page.loaded(old.clone());
        assert_eq!(page.panel["message"], Value::Null);
        if change {
            page.typed(TITLE, "Mine");
        }
        let save = page.saving();
        if change {
            old = stored(&save.request["body"], 1, "b1", 2);
            old["type"]["version"] = json!(6);
        } else {
            old["type"]["version"] = json!(7);
        }
        page.answer(&save, 200, item_body(old.clone(), None));
        assert_eq!(page.panel, Value::Null);
        page.reloaded(vec![old], 1);
        assert!(page.effects().contains(&say("The item was saved.")));
        page.event(json!({ "event": "new_row" }));
        assert_eq!(page.panel["message"], Value::Null);
        page.typed(CODE, "N");
        page.saving();
    }
}

#[test]
fn why_saving_is_blocked_is_not_hidden_by_an_older_refusal() {
    let mut page = Page::adding();
    let save = page.saving();
    page.answer(&save, 413, json!({ "error": "too_large" }));
    assert_eq!(page.panel["message"], "That is too large.");
    let patch = page.patch_title("Cell");
    let after = newer_type(saved(whole(1), TITLE, json!("Cell"), "b1", 2, "Me"));
    page.answer(&patch, 200, item_body(after, None));
    assert_eq!(page.panel["message"], TYPE_CHANGED);
    // A newer message comes beside it.
    page.event(json!({ "event": "add_entry", "group": id(DELIVERY), "parent": null }));
    assert_eq!(
        page.panel["message"],
        format!("This group holds only one entry. {TYPE_CHANGED}")
    );
}

#[test]
fn parts_lost_to_a_changed_type_are_named() {
    let mut page = Page::of(with_parts(), json!({}));
    page.open_row(1);
    page.loaded(whole(1));
    let lamp = page.add(LINES, &Value::Null, PRODUCT, "Lamp");
    let bulb = page.add(PARTS, &lamp, PART, "Bulb");
    let save = page.saving();
    let made = stored(&save.request["body"], 1, "b1", 2);
    for (lose_entry, named) in [(true, "Parts"), (false, "Part name")] {
        let mut page = Page::of(with_parts(), json!({}));
        page.open_row(1);
        page.loaded(whole(1));
        assert_eq!(page.add(LINES, &Value::Null, PRODUCT, "Lamp"), lamp);
        assert_eq!(page.add(PARTS, &lamp, PART, "Bulb"), bulb);
        let save = page.saving();
        let mut made = made.clone();
        let parts = &mut made["groups"][s(LINES)][2]["groups"][s(PARTS)];
        if lose_entry {
            *parts = json!([]);
        } else {
            parts[0]["values"] = json!({});
        }
        page.answer(&save, 200, item_body(made, None));
        let message = page.panel["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("been saved: {named}.")),
            "{message}"
        );
        assert_eq!(page.panel["dirty"], true);
    }
}

#[test]
fn a_refused_part_is_found_in_its_line() {
    let mut page = Page::of(with_parts(), json!({}));
    page.open_row(1);
    page.loaded(whole(1));
    let lamp = page.add(LINES, &Value::Null, PRODUCT, "Lamp");
    let bulb = page.add(PARTS, &lamp, PART, "Bulb");
    let save = page.saving();
    page.answer(&save, 422, refused(PART, "Wrong."));
    assert_eq!(page.effects(), [focus(bulb, PART)]);
    page.add(PARTS, &lamp, PART, "Shade");
    let save = page.saving();
    page.answer(&save, 422, refused(PART, "Wrong."));
    assert_eq!(page.panel["message"], "Part name: Wrong.");
}

#[test]
fn entries_lost_to_a_changed_type_are_named() {
    let mut page = Page::open();
    page.event(json!({ "event": "add_entry", "group": id(LINES), "parent": null }));
    let key = page.lines()[2]["key"].clone();
    page.typed_at(key, PRODUCT, "Lamp");
    let save = page.saving();
    let mut made = newer_type(stored(&save.request["body"], 1, "b1", 2));
    made["groups"] = whole(1)["groups"].clone();
    page.answer(&save, 200, item_body(made, None));
    let message = page.panel["message"].as_str().unwrap();
    assert!(message.contains("been saved: Lines."), "{message}");
    assert_eq!(page.panel["dirty"], true);
    assert_eq!(page.products(), ["Chair", "Desk", "Lamp"]);
}

#[test]
fn a_refused_column_that_is_not_in_the_form() {
    let mut page = Page::adding();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.answer(&save, 422, refused(99, "A value is required."));
    assert_eq!(
        page.panel["message"],
        "Nothing was saved, because this list’s fields have changed. Copy what you typed, then \
         reload the page."
    );
    assert_eq!(page.value(TITLE), "Mine");
    assert_eq!(page.panel["row"], Value::Null);
    assert_eq!(page.panel["dirty"], true);
    page.save();
    page.nothing_sent();
}

// Beside the rows.

#[test]
fn a_cell_edit_updates_a_clean_panel() {
    let mut page = Page::open();
    let revision = page.panel["revision"].as_u64().unwrap();
    let patch = page.patch_title("Cell");
    let after = saved(whole(1), TITLE, json!("Cell"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(after, None));
    assert_eq!(page.value(TITLE), "Cell");
    assert_eq!(page.panel["title"], "Cell");
    assert_eq!(page.panel["dirty"], false);
    assert!(page.panel["revision"].as_u64().unwrap() > revision);
    page.typed(CODE, "D");
    assert_eq!(page.saving().request["body"]["version"], "b1");
}

#[test]
fn a_cell_edit_leaves_a_changed_panel_alone() {
    let mut page = Page::open();
    page.typed(CODE, "D");
    let patch = page.patch_title("Cell");
    let after = saved(whole(1), TITLE, json!("Cell"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(after.clone(), None));
    assert_eq!(page.value(TITLE), "Item 1");
    assert_eq!(page.value(CODE), "D");
    let save = page.saving();
    assert_eq!(save.request["body"]["version"], "a1");
    page.answer(&save, 409, item_body(after, Some("item_changed")));
    assert!(page.panel["conflict"].as_str().unwrap().starts_with("Me"));
    assert_eq!(page.value(CODE), "D");
}

#[test]
fn saves_of_one_item_go_one_at_a_time() {
    // The panel waits for a cell.
    let mut page = Page::open();
    let patch = page.patch_title("Cell");
    page.save();
    page.nothing_sent();
    assert_eq!(page.panel["saving"], true);
    let after = saved(whole(1), TITLE, json!("Cell"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(after, None));
    let save = page.only("save_row");
    assert_eq!(save.request["body"]["version"], "b1");
    assert_eq!(save.request["body"]["values"][s(TITLE)], "Cell");

    // A cell waits for the panel, and goes on from its version.
    page.event(json!({ "event": "start_cell", "row": id(ITEM + 1), "column": id(TITLE) }));
    page.event(json!({ "event": "finish_cell", "value": "Again", "by": "enter" }));
    page.nothing_sent();
    let mine = stored(&save.request["body"], 1, "c1", 3);
    page.answer(&save, 200, item_body(mine, None));
    let patch = page
        .sent
        .iter()
        .find(|sent| sent.request["request"] == "patch_row")
        .unwrap();
    assert_eq!(patch.request["body"]["version"], "c1");

    // A save of another item doesn't wait.
    let mut page = Page::open();
    page.patch_title("Cell");
    page.open_row(2);
    page.loaded(whole(2));
    page.saving();
}

#[test]
fn an_old_answer_does_not_fill_the_panel() {
    let mut page = Page::new(json!({}));
    let patch = page.patch_title("Cell");
    page.open_row(1);
    let get = page.only("get_row");
    let after = saved(whole(1), TITLE, json!("Cell"), "b1", 2, "Me");
    page.answer(&patch, 200, item_body(after.clone(), None));
    // Read before the cell was saved.
    page.answer(&get, 200, item_body(whole(1), None));
    page.loaded(after);
    assert_eq!(page.value(TITLE), "Cell");
}

#[test]
fn the_open_row_deleted_elsewhere() {
    let mut page = Page::open();
    let patch = page.patch_title("Cell");
    page.answer(&patch, 404, json!({ "error": "not_found" }));
    assert_eq!(page.panel, Value::Null);

    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.answer(&save, 404, json!({ "error": "not_found" }));
    assert_eq!(
        page.panel["message"],
        "This item was deleted, so it can’t be saved. Copy what you typed before you close it."
    );
    assert_eq!(page.value(TITLE), "Mine");
    page.reloaded(vec![item(2)], 1);
    page.save();
    page.nothing_sent();
    assert_eq!(page.panel["dirty"], true);
}

#[test]
fn the_panel_deletes_its_row() {
    let mut page = Page::open();
    page.event(json!({ "event": "delete_panel_row" }));
    assert_eq!(
        page.effects(),
        [json!({ "effect": "ask", "question": "delete_row" })]
    );
    page.nothing_sent();
    page.confirm("delete_row");
    let delete = page.only("delete_row");
    assert_eq!(
        delete.request,
        json!({ "request": "delete_row", "id": id(ITEM + 1), "version": "a1" })
    );
    // A save waits until it is known whether the item is still there.
    page.typed(TITLE, "Mine");
    page.save();
    page.nothing_sent();
    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.value(TITLE), "Mine");
    assert_eq!(page.panel["saving"], false);
    assert!(page.panel["message"].as_str().unwrap().contains("deleted"));
    assert_eq!(
        page.effects(),
        [say("The item was moved to the recycle bin.")]
    );
    page.only("run_query");

    // A clean panel closes, also when its item is not among the rows any more.
    let mut page = Page::open();
    page.event(json!({ "event": "refresh" }));
    page.reloaded(vec![item(2)], 1);
    page.event(json!({ "event": "delete_panel_row" }));
    page.confirm("delete_row");
    let delete = page.only("delete_row");
    page.answer(&delete, 204, Value::Null);
    assert_eq!(page.panel, Value::Null);
}

#[test]
fn a_delete_waits_for_the_panels_save() {
    let mut page = Page::open();
    page.typed(TITLE, "Mine");
    let save = page.saving();
    page.event(json!({ "event": "delete_row", "row": id(ITEM + 1) }));
    page.confirm("delete_row");
    page.nothing_sent();
    let mine = stored(&save.request["body"], 1, "b1", 2);
    page.answer(&save, 200, item_body(mine, None));
    let delete = page
        .sent
        .iter()
        .find(|sent| sent.request["request"] == "delete_row")
        .unwrap();
    assert_eq!(delete.request["version"], "b1");
}

#[test]
fn a_newer_type_is_noticed_in_the_servers_own_item_json() {
    // An item as the server writes it: every field of its record, the type under "type".
    let mut page = Page::adding();
    let save = page.saving();
    let mut made = stored(&save.request["body"], 4, "n1", 2);
    made["schema"] = json!(1);
    made["list"] = json!(id(2));
    made["deleted"] = Value::Null;
    made["type"] = json!({ "id": id(1), "version": 8 });
    assert!(made.get("content_type").is_none());
    page.answer(&save, 201, item_body(made, None));
    assert_eq!(
        page.panel["message"],
        "The item was saved, but this list’s fields have changed, so some values may not have \
         been saved. Copy what you typed, then reload the page."
    );
}
