//! The rows of the open view: reading them, their details, and deleting one.
//!
//! One query counts at a time: asking again makes any older one late. Lanes need every row, so
//! their query goes on window after window until all are here. The rows on screen change only when
//! the whole answer is in, and stay when there is none.
//!
//! Answers about one row (a save, a conflict, its details) and those of a query can cross on the
//! way. [`RowSession::learn`] decides which is newer, so a row never goes back to values that are
//! known to be old.
//!
//! Editing a cell is in `cell`, lanes and moving their cards in `lanes`, the saves both lead to in
//! `saves`, and what the page draws in `screen`.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};
use table_core::{BoundValue, ResolvedGroup, Stamp, ViewMode, ViewRecord, parse_bound};
use uuid::Uuid;

use crate::answers::{error_code, refusal, succeeded, take};
use crate::protocol::{Config, Effect, Event, QueryBody, Question, Request};
use crate::table::Session;
use crate::views::{Reload, Turn};
use cell::Cell;
use saves::Save;

mod cell;
mod lanes;
mod saves;
mod screen;

/// The rows of one query for lanes: the most the server answers with.
const LANES_WINDOW: i64 = 200;

const ITEM_GONE: &str = "That item could not be found. It may have been deleted.";

/// An item as the server sends it.
#[derive(Debug, Deserialize)]
struct Item {
    id: Uuid,
    /// Beside the item instead when the answer is about one item.
    #[serde(default)]
    version: String,
    values: Map<String, Value>,
    /// The entries of its groups. A query leaves them out.
    #[serde(default)]
    groups: Value,
    created: Stamp,
    modified: Option<Stamp>,
}

impl Item {
    /// Takes the item and its version out of an answer about one item.
    fn read(body: &mut Value) -> Option<Self> {
        let version = take(body, "version")?;
        let item = take(body, "item")?;
        Some(Self { version, ..item })
    }

    fn value(&self, column: Uuid) -> &Value {
        self.values.get(&column.to_string()).unwrap_or(&Value::Null)
    }

    fn last_saved(&self) -> &Stamp {
        self.modified.as_ref().unwrap_or(&self.created)
    }

    /// Who saved it last, as a sentence begins.
    fn saved_by(&self) -> &str {
        match self.last_saved().by.name.as_str() {
            "" => "Someone",
            name => name,
        }
    }

    /// Whether it was last saved before `other` was. The same moment can be written in several
    /// ways, so the moments are compared and not their texts.
    fn is_older_than(&self, other: &Self) -> bool {
        let moment = |item: &Self| parse_bound(&item.last_saved().at);
        match (moment(self), moment(other)) {
            (Some(BoundValue::Timestamp(this)), Some(BoundValue::Timestamp(other))) => this < other,
            _ => false,
        }
    }
}

/// An item and how recent it is.
#[derive(Debug)]
struct Known {
    item: Item,
    /// The last request sent when it was learnt. The answer to a later one is at least as new.
    after: u32,
}

/// Rows as a query gave them.
#[derive(Debug, Default)]
struct Listed {
    /// Where the page begins.
    offset: i64,
    /// The size of the page, or `None` for lanes, which have all rows.
    size: Option<i64>,
    /// How many rows match, the pinned ones not counted.
    total: i64,
    items: Vec<Uuid>,
    pinned: Vec<Uuid>,
}

/// The query whose answer is awaited.
#[derive(Debug)]
struct Query {
    number: u32,
    /// What it and the windows before it gave so far.
    read: Listed,
}

/// A row whose repeating groups are shown.
#[derive(Debug)]
struct Detail {
    row: Uuid,
    /// The request for the item, while it is out.
    number: Option<u32>,
    /// The version the groups, or the failure, are of.
    version: Option<String>,
    failed: Option<String>,
    groups: Option<Value>,
}

/// An item the person agreed to delete.
#[derive(Debug)]
struct Deletion {
    row: Uuid,
    version: String,
    /// Its request. It waits until no save of the item is out.
    number: Option<u32>,
}

/// The rows of the open view.
#[derive(Debug)]
pub(crate) struct RowSession {
    /// The items on screen, and those learnt since the last whole answer.
    known: BTreeMap<Uuid, Known>,
    listed: Listed,
    /// The page last asked for, counted from 1.
    page: u32,
    query: Option<Query>,
    /// Why the last query failed, if it did.
    failed: Option<String>,
    details: Vec<Detail>,
    cell: Option<Cell>,
    /// The changes of single values that are out or waiting, oldest first.
    saves: Vec<Save>,
    last_save: u32,
    /// How many cards are shown of each lane for which that was raised.
    more: Vec<(Option<String>, usize)>,
    /// The item the person was asked about deleting.
    asked: Option<Uuid>,
    deletions: Vec<Deletion>,
}

impl RowSession {
    pub(crate) fn new() -> Self {
        Self {
            known: BTreeMap::new(),
            listed: Listed::default(),
            page: 1,
            query: None,
            failed: None,
            details: Vec::new(),
            cell: None,
            saves: Vec::new(),
            last_save: 0,
            more: Vec::new(),
            asked: None,
            deletions: Vec::new(),
        }
    }

    /// Handles an event of the page, or an answer to one of its own requests. `view` is the open
    /// view.
    pub(crate) fn handle(&mut self, event: Event, view: &ViewRecord, turn: &mut Turn<'_>) {
        match event {
            Event::Answered {
                number,
                status,
                body,
            } => self.answered(number, status, body, view, turn),
            Event::GoToPage { page } => {
                let new = page != self.page || self.failed.is_some();
                if page > 0 && new && view.mode != ViewMode::Kanban {
                    self.page = page;
                    self.details.clear();
                    self.read(view, turn);
                }
            }
            Event::ToggleDetails { row } => {
                if self.details.iter().any(|detail| detail.row == row) {
                    self.details.retain(|detail| detail.row != row);
                } else if self.is_listed(row) && has_details(view, turn.config) {
                    self.details.push(Detail {
                        row,
                        number: None,
                        version: None,
                        failed: None,
                        groups: None,
                    });
                }
            }
            Event::StartCell { row, column } => self.start_cell(row, column, view, turn.config),
            Event::FinishCell { value, .. } => self.finish_cell(value, turn.config),
            Event::CancelCell {} => {
                self.cell.take_if(|cell| !cell.is_saving());
            }
            Event::DropCard { row, lane } => self.drop_card(row, lane, view, turn.config),
            Event::MoreCards { lane } => self.show_more(lane),
            Event::DeleteRow { row } => {
                if turn.config.can.delete && self.is_usable(row) {
                    self.asked = Some(row);
                    turn.effect(Effect::Ask {
                        question: Question::DeleteRow,
                    });
                }
            }
            Event::Confirmed {
                question: Question::DeleteRow,
            } => {
                let asked = self.asked.take().filter(|row| self.is_usable(*row));
                if let Some(known) = asked.and_then(|row| self.known.get(&row)) {
                    self.deletions.push(Deletion {
                        row: known.item.id,
                        version: known.item.version.clone(),
                        number: None,
                    });
                }
            }
            Event::Refresh {} => self.read(view, turn),
            _ => {}
        }
    }

    /// Reads the rows again after a change to the open view.
    pub(crate) fn reload(&mut self, reload: Reload, view: &ViewRecord, turn: &mut Turn<'_>) {
        match reload {
            Reload::No => return,
            Reload::SamePage => {}
            Reload::FirstPage => {
                self.page = 1;
                self.details.clear();
                self.more.clear();
            }
        }
        self.read(view, turn);
    }

    /// Closes what went with its row or column, and sends what has become due.
    pub(crate) fn settle(&mut self, view: &ViewRecord, turn: &mut Turn<'_>) {
        self.settle_cell(view, turn);
        self.send_saves(turn);
        let saves = &self.saves;
        for deletion in &mut self.deletions {
            if deletion.number.is_none() && !saves.iter().any(|save| save.row == deletion.row) {
                let request = Request::DeleteRow {
                    id: deletion.row,
                    version: deletion.version.clone(),
                };
                deletion.number = Some(turn.out.send(Session::Rows, request, false));
            }
        }
        let listed = &self.listed;
        self.details.retain(|detail| listed.has(detail.row));
        for detail in &mut self.details {
            let known = self.known.get(&detail.row);
            let version = known.map(|known| &known.item.version);
            if detail.number.is_none() && detail.version.as_ref() != version {
                let request = Request::GetRow { id: detail.row };
                detail.number = Some(turn.out.send(Session::Rows, request, false));
                detail.failed = None;
            }
        }
    }

    /// Whether the row is on screen.
    fn is_listed(&self, row: Uuid) -> bool {
        self.listed.has(row)
    }

    /// Whether the row is on screen and not being deleted.
    fn is_usable(&self, row: Uuid) -> bool {
        self.is_listed(row) && !self.deletions.iter().any(|deletion| deletion.row == row)
    }

    // Reading.

    /// Asks for the page, or for the first window of the lanes.
    fn read(&mut self, view: &ViewRecord, turn: &mut Turn<'_>) {
        let size = (view.mode != ViewMode::Kanban).then_some(i64::from(view.page_size));
        let before = i64::from(self.page.saturating_sub(1));
        let read = Listed {
            offset: size.map_or(0, |size| before.saturating_mul(size)),
            size,
            ..Listed::default()
        };
        self.failed = None;
        self.ask(read, view, turn);
    }

    /// Asks for the rows that follow those in `read`.
    fn ask(&mut self, read: Listed, view: &ViewRecord, turn: &mut Turn<'_>) {
        let body = QueryBody {
            filters: view.filters.clone(),
            sort: view.sort.clone(),
            pinned: view.pinned.clone(),
            offset: read.offset.saturating_add(count(&read.items)),
            limit: read.size.unwrap_or(LANES_WINDOW),
        };
        let number = turn
            .out
            .send(Session::Rows, Request::RunQuery { body }, false);
        self.query = Some(Query { number, read });
    }

    fn answered(
        &mut self,
        number: u32,
        status: u16,
        body: Value,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let out = Some(number);
        if let Some(query) = self.query.take_if(|query| query.number == number) {
            self.query_answered(query, status, body, view, turn);
        } else if let Some(at) = self.saves.iter().position(|save| save.number == out) {
            let save = self.saves.remove(at);
            self.save_answered(save, number, status, body, view, turn);
        } else if let Some(at) = self.deletions.iter().position(|gone| gone.number == out) {
            let deletion = self.deletions.remove(at);
            self.deletion_answered(&deletion, number, status, body, view, turn);
        } else if let Some(at) = self.details.iter().position(|detail| detail.number == out) {
            self.detail_answered(at, number, status, body, turn);
        }
        // Anything else is late: its query was replaced, or its details were closed.
    }

    fn query_answered(
        &mut self,
        query: Query,
        status: u16,
        mut body: Value,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let Query { number, mut read } = query;
        let (true, Some(items), Some(pinned), Some(total)) = (
            succeeded(status),
            take::<Vec<Item>>(&mut body, "items"),
            take::<Vec<Item>>(&mut body, "pinned"),
            take::<i64>(&mut body, "total"),
        ) else {
            let resolved = &turn.config.resolved;
            self.failed = Some(refusal(status, &error_code(&body), &body, resolved));
            return;
        };
        let nothing = items.is_empty();
        read.total = total;
        read.items.extend(items.iter().map(|item| item.id));
        read.pinned = pinned.iter().map(|item| item.id).collect();
        for item in items.into_iter().chain(pinned) {
            self.learn(item, number, turn);
        }
        match read.size {
            None if !nothing && count(&read.items) < total => {
                self.ask(read, view, turn);
                return;
            }
            // The page is past the end, because rows were deleted or no longer match.
            Some(size) if nothing && self.page > 1 => {
                let last = u32::try_from(pages(total, size)).unwrap_or(u32::MAX);
                if last < self.page {
                    self.page = last;
                    self.read(view, turn);
                    return;
                }
            }
            _ => {}
        }
        // Only what is on screen stays known. A row that moved down while the windows were read
        // came twice, and is kept once.
        let mut before = std::mem::take(&mut self.known);
        let known = &mut self.known;
        let mut keep = |row: &Uuid| match before.remove(row) {
            Some(found) => known.insert(*row, found).is_none(),
            None => false,
        };
        read.items.retain(&mut keep);
        read.pinned
            .retain(|row| read.items.contains(row) || keep(row));
        self.listed = read;
    }

    /// Takes an item the answer to request `number` brought, unless what is known of it is newer:
    /// learnt after that request was sent, and saved later.
    fn learn(&mut self, item: Item, number: u32, turn: &Turn<'_>) {
        let newer = self
            .known
            .get(&item.id)
            .is_some_and(|known| number <= known.after && item.is_older_than(&known.item));
        if !newer {
            let after = turn.out.last_number();
            self.known.insert(item.id, Known { item, after });
        }
    }

    /// As [`Self::learn`], for an answer that has the item's groups too.
    fn learn_whole(&mut self, mut item: Item, number: u32, turn: &Turn<'_>) {
        if let Some(detail) = self.details.iter_mut().find(|detail| detail.row == item.id) {
            *detail = Detail {
                row: item.id,
                number: None,
                version: Some(item.version.clone()),
                failed: None,
                groups: Some(item.groups.take()),
            };
        }
        self.learn(item, number, turn);
    }

    fn detail_answered(
        &mut self,
        at: usize,
        number: u32,
        status: u16,
        mut body: Value,
        turn: &Turn<'_>,
    ) {
        if let Some(item) = Item::read(&mut body).filter(|_| succeeded(status)) {
            self.learn_whole(item, number, turn);
        } else if let Some(detail) = self.details.get_mut(at) {
            let known = self.known.get(&detail.row);
            detail.number = None;
            detail.version = known.map(|known| known.item.version.clone());
            detail.failed = Some(if status == 404 {
                ITEM_GONE.to_owned()
            } else {
                refusal(status, &error_code(&body), &body, &turn.config.resolved)
            });
        }
    }

    // Deleting.

    fn deletion_answered(
        &mut self,
        deletion: &Deletion,
        number: u32,
        status: u16,
        mut body: Value,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let error = error_code(&body);
        match (status, error.as_str(), Item::read(&mut body)) {
            (200..=299 | 404, ..) => {
                self.forget(deletion.row);
                turn.say(if status == 404 {
                    ITEM_GONE
                } else {
                    "The item was moved to the recycle bin."
                });
                self.read(view, turn);
            }
            (409, "item_changed", Some(item)) => {
                turn.say(format!(
                    "{} saved this item meanwhile. It was not deleted.",
                    item.saved_by()
                ));
                self.learn_whole(item, number, turn);
            }
            _ => {
                let reason = refusal(status, &error, &body, &turn.config.resolved);
                turn.say(format!("The item was not deleted. {reason}"));
            }
        }
    }

    /// Takes an item that no longer exists off the screen.
    fn forget(&mut self, row: Uuid) {
        let before = self.listed.items.len();
        self.listed.items.retain(|listed| *listed != row);
        if self.listed.items.len() < before {
            self.listed.total = self.listed.total.saturating_sub(1);
        }
        self.listed.pinned.retain(|pinned| *pinned != row);
        self.saves.retain(|save| save.row != row);
        self.deletions.retain(|deletion| deletion.row != row);
    }
}

impl Listed {
    fn has(&self, row: Uuid) -> bool {
        self.pinned.contains(&row) || self.items.contains(&row)
    }
}

fn count(rows: &[Uuid]) -> i64 {
    i64::try_from(rows.len()).unwrap_or(i64::MAX)
}

/// How many pages of `size` hold `total` rows. No rows are one empty page.
fn pages(total: i64, size: i64) -> i64 {
    total
        .saturating_sub(1)
        .max(0)
        .checked_div(size)
        .unwrap_or(0)
        .saturating_add(1)
}

/// Whether rows can show their repeating groups: in a table, when the items can have some.
fn has_details(view: &ViewRecord, config: &Config) -> bool {
    fn repeats(group: &ResolvedGroup) -> bool {
        group.repeating || group.groups.iter().any(repeats)
    }
    view.mode == ViewMode::Table && config.resolved.root.groups.iter().any(repeats)
}
