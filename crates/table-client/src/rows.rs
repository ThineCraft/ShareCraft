//! The rows of the open view: reading them, their details, and deleting one.
//!
//! One query counts at a time: asking again makes any older one late. Lanes need every row, so
//! their query goes on window after window until all are here, and starts over when the items
//! changed meanwhile. The rows on screen change only when the whole answer is in. When there is
//! none they stay, unless they were read with other settings than the view has now.
//!
//! Answers about one row (a save, a conflict, its details) and those of a query can cross on the
//! way. [`RowSession::learn`] decides which is newer, so a row never goes back to values that are
//! known to be old.
//!
//! Editing a cell is in `cell`, lanes and moving their cards in `lanes`, the saves both lead to in
//! `saves`, and what the page draws in `screen`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use table_core::{
    BoundValue, ColumnKind, Filter, ResolvedField, ResolvedGroup, ResolvedType, SortKey, Stamp,
    ViewMode, ViewRecord, parse_bound,
};
use uuid::Uuid;

use crate::answers::{error_code, refusal, succeeded, take};
use crate::protocol::{Config, Effect, Event, QueryBody, Question, Request};
use crate::table::Session;
use crate::views::{Reload, Turn};
use cell::Cell;
use saves::Save;

pub(crate) mod cell;
mod lanes;
mod saves;
mod screen;

/// The rows of one query for lanes: the most the server answers with.
const LANES_WINDOW: i64 = 200;

/// How many times in a row the lanes are read again because others changed the items meanwhile.
const LANES_AGAIN: u8 = 3;

pub(crate) const ITEM_GONE: &str = "That item could not be found. It may have been deleted.";
const SAVED: &str = "The item was saved.";

/// An item as the server sends it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Item {
    pub(crate) id: Uuid,
    /// Beside the item instead when the answer is about one item.
    #[serde(default)]
    pub(crate) version: String,
    /// The type it is shown by, the server's "type". A query leaves it out.
    #[serde(rename = "type")]
    content_type: Option<ItemType>,
    values: Map<String, Value>,
    /// The entries of its groups. A query leaves them out.
    #[serde(default)]
    groups: Value,
    created: Stamp,
    modified: Option<Stamp>,
}

#[derive(Clone, Debug, Deserialize)]
struct ItemType {
    version: u32,
}

/// What the rows learnt of an item, which its panel may have to follow.
#[derive(Debug)]
pub(crate) enum News {
    /// The item as it is now, with its groups.
    Is(Box<Item>),
    /// It no longer exists.
    Gone(Uuid),
}

impl Item {
    /// The item as the form reads it.
    pub(crate) fn json(&self) -> Value {
        json!({ "id": self.id, "values": self.values, "groups": self.groups })
    }

    /// Whether the list's type has changed since the page read it. An older version says nothing:
    /// a save that changed nothing is answered with the one the item was last saved under.
    pub(crate) fn has_newer_type(&self, resolved: &ResolvedType) -> bool {
        let content_type = self.content_type.as_ref();
        content_type.is_some_and(|content_type| content_type.version > resolved.version)
    }

    /// What the item goes by: the value of its first text field.
    pub(crate) fn title(&self, resolved: &ResolvedType) -> String {
        let mut fields = resolved.root.fields.iter();
        fields
            .find(|field| matches!(field.column.kind, ColumnKind::Text { .. }))
            .and_then(|field| self.value(field.column.id).as_str())
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or("Untitled item")
            .to_owned()
    }

    /// Takes the item and its version out of an answer about one item.
    pub(crate) fn read(body: &mut Value) -> Option<Self> {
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
    pub(crate) fn saved_by(&self) -> &str {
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

/// What decides which rows a query gives, and how they are paged.
#[derive(Debug, PartialEq, Eq)]
struct Settings {
    /// The view. A person's automatic copy counts as the view it was made of, since it takes its
    /// place.
    view: Uuid,
    filters: Vec<Filter>,
    sort: Vec<SortKey>,
    pinned: Vec<Uuid>,
    mode: ViewMode,
    page_size: u16,
}

impl Settings {
    fn of(view: &ViewRecord) -> Self {
        Self {
            // All items has the nil identifier, and no copy of it has a parent.
            view: if view.auto {
                view.parent.unwrap_or_default()
            } else {
                view.id
            },
            filters: view.filters.clone(),
            sort: view.sort.clone(),
            pinned: view.pinned.clone(),
            mode: view.mode,
            page_size: view.page_size,
        }
    }
}

/// Rows as a query gave them.
#[derive(Debug, Default)]
struct Listed {
    /// What they were asked for with, or `None` when there was no answer yet.
    settings: Option<Settings>,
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
    /// Whether the number of rows changed between those windows.
    changed: bool,
    /// How many times the lanes were read again for a change by others.
    again: u8,
    /// The rows that earlier queries with the same filters gave.
    seen: BTreeSet<Uuid>,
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
    /// Whether that was for want of a connection or the server's own fault, and not a refusal, so
    /// that asking the same again can help.
    can_retry: bool,
    details: Vec<Detail>,
    cell: Option<Cell>,
    /// The changes of single values that are out or waiting, oldest first.
    saves: Vec<Save>,
    last_save: u32,
    /// The items saved here since the lanes were last read without a change meanwhile.
    saved: BTreeSet<Uuid>,
    /// How many cards are shown of each lane for which that was raised.
    more: Vec<(Option<String>, usize)>,
    /// The item the person was asked about deleting, and the version the panel shows if it was
    /// asked there.
    asked: Option<(Uuid, Option<String>)>,
    deletions: Vec<Deletion>,
    /// The items saved in the panel that are to be shown when the rows are read again.
    to_show: Vec<Uuid>,
    /// What the event being handled brought, until the panel has heard it.
    news: Option<News>,
}

impl RowSession {
    pub(crate) fn new() -> Self {
        Self {
            known: BTreeMap::new(),
            listed: Listed::default(),
            page: 1,
            query: None,
            failed: None,
            can_retry: false,
            details: Vec::new(),
            cell: None,
            saves: Vec::new(),
            last_save: 0,
            saved: BTreeSet::new(),
            more: Vec::new(),
            asked: None,
            deletions: Vec::new(),
            to_show: Vec::new(),
            news: None,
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
                if self.is_usable(row) {
                    self.ask_delete(row, None, turn);
                }
            }
            Event::Confirmed {
                question: Question::DeleteRow,
            } => {
                let asked = self.asked.take();
                if let Some((row, version)) = asked.filter(|(row, _)| !self.is_deleting(*row)) {
                    let known = self.known.get(&row).filter(|_| self.is_listed(row));
                    let version = version.or_else(|| Some(known?.item.version.clone()));
                    self.deletions.extend(version.map(|version| Deletion {
                        row,
                        version,
                        number: None,
                    }));
                }
            }
            Event::Refresh {} => self.refresh(view, turn),
            _ => {}
        }
    }

    fn refresh(&mut self, view: &ViewRecord, turn: &mut Turn<'_>) {
        // Details that failed to load are asked for again too.
        for detail in self.details.iter_mut().filter(|one| one.failed.is_some()) {
            detail.version = None;
        }
        self.read(view, turn);
    }

    /// Reads the rows again when the person has a view's save tried again and the last read failed
    /// too, unless the server refused it. Rows that are being read have not failed.
    pub(crate) fn retry(&mut self, view: &ViewRecord, turn: &mut Turn<'_>) {
        if self.failed.is_some() && self.can_retry {
            self.refresh(view, turn);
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

    /// Closes what went with its row or column, and sends what has become due. `panel` is the item
    /// the panel is saving.
    pub(crate) fn settle(&mut self, view: &ViewRecord, panel: Option<Uuid>, turn: &mut Turn<'_>) {
        self.settle_cell(view, turn);
        self.send_saves(panel, turn);
        let saves = &self.saves;
        for deletion in &mut self.deletions {
            let saving = panel == Some(deletion.row);
            if deletion.number.is_none()
                && !saving
                && !saves.iter().any(|save| save.row == deletion.row)
            {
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
    pub(crate) fn is_usable(&self, row: Uuid) -> bool {
        self.is_listed(row) && !self.is_deleting(row)
    }

    fn is_deleting(&self, row: Uuid) -> bool {
        self.deletions.iter().any(|deletion| deletion.row == row)
    }

    /// Whether a save or the deletion of the item is under way here, so that the panel's save of
    /// it must wait.
    pub(crate) fn is_busy(&self, row: Uuid) -> bool {
        self.is_deleting(row) || self.saves.iter().any(|save| save.row == row)
    }

    /// What a row on screen goes by, or an empty text for another.
    pub(crate) fn title(&self, row: Uuid, resolved: &ResolvedType) -> String {
        let known = self.known.get(&row);
        known.map_or_else(String::new, |known| known.item.title(resolved))
    }

    pub(crate) fn take_news(&mut self) -> Option<News> {
        self.news.take()
    }

    /// Reads the rows again after a save in the panel, and then shows `row` or says where it is.
    pub(crate) fn show_saved(&mut self, row: Uuid, view: &ViewRecord, turn: &mut Turn<'_>) {
        self.to_show.push(row);
        self.read(view, turn);
    }

    /// Says what became of the items saved in the panel, now that the rows are here.
    fn show(&mut self, turn: &mut Turn<'_>) {
        for row in std::mem::take(&mut self.to_show) {
            if self.is_listed(row) {
                turn.effect(Effect::Highlight { row });
                turn.say(SAVED);
            } else if self.listed.total > count(&self.listed.items) {
                // Whether it is on another page can't be told from this one.
                turn.say("Saved. This item isn’t on this page.");
            } else {
                turn.say("Saved. This item isn’t in the current view.");
            }
        }
    }

    // Reading.

    /// Asks for the page, or for the first window of the lanes.
    pub(crate) fn read(&mut self, view: &ViewRecord, turn: &mut Turn<'_>) {
        let size = (view.mode != ViewMode::Kanban).then_some(i64::from(view.page_size));
        let before = i64::from(self.page.saturating_sub(1));
        let same_filters = |read: &Listed| {
            let settings = read.settings.as_ref();
            settings.is_some_and(|settings| settings.filters == view.filters)
        };
        let mut seen = BTreeSet::new();
        if let Some(stopped) = self.query.take().filter(|query| same_filters(&query.read)) {
            seen = stopped.seen;
            seen.extend(stopped.read.items);
        }
        if same_filters(&self.listed) {
            seen.extend(&self.listed.items);
        }
        let query = Query {
            number: 0,
            read: Listed {
                settings: Some(Settings::of(view)),
                offset: size.map_or(0, |size| before.saturating_mul(size)),
                size,
                ..Listed::default()
            },
            changed: false,
            again: 0,
            seen,
        };
        self.failed = None;
        self.ask(query, view, turn);
    }

    /// Sends `query` for the rows that follow those it has read.
    fn ask(&mut self, mut query: Query, view: &ViewRecord, turn: &mut Turn<'_>) {
        let read = &query.read;
        let body = QueryBody {
            filters: view.filters.clone(),
            sort: view.sort.clone(),
            pinned: view.pinned.clone(),
            offset: read.offset.saturating_add(count(&read.items)),
            limit: read.size.unwrap_or(LANES_WINDOW),
        };
        query.number = turn
            .out
            .send(Session::Rows, Request::RunQuery { body }, false);
        self.query = Some(query);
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
        mut query: Query,
        status: u16,
        mut body: Value,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let read = &mut query.read;
        let (true, Some(items), Some(pinned), Some(total)) = (
            succeeded(status),
            take::<Vec<Item>>(&mut body, "items"),
            take::<Vec<Item>>(&mut body, "pinned"),
            take::<i64>(&mut body, "total"),
        ) else {
            let resolved = &turn.config.resolved;
            self.failed = Some(refusal(status, &error_code(&body), &body, resolved));
            self.can_retry = !(400..500).contains(&status);
            // Rows of another filter or view would look like those of this one.
            if self.listed.settings != read.settings {
                self.listed = Listed::default();
                self.known.clear();
            }
            for _ in std::mem::take(&mut self.to_show) {
                turn.say(SAVED);
            }
            return;
        };
        let nothing = items.is_empty();
        query.changed |= !read.items.is_empty() && read.total != total;
        read.total = total;
        read.items.extend(items.iter().map(|item| item.id));
        read.pinned = pinned.iter().map(|item| item.id).collect();
        for item in items.into_iter().chain(pinned) {
            self.learn(item, query.number, turn);
        }
        match read.size {
            None if !nothing && count(&read.items) < total => {
                self.ask(query, view, turn);
                return;
            }
            // An item that moved between the windows comes twice, or makes another one do so.
            // Then one can be missing too.
            None if query.changed || repeats(&read.items) => {
                if query.again < LANES_AGAIN {
                    query.again = query.again.saturating_add(1);
                    query.changed = false;
                    query.seen.extend(read.items.drain(..));
                    self.ask(query, view, turn);
                    return;
                }
                // The person must not lose an item they just changed, so one that this view gave
                // before stays. Without a sort it would come first.
                let saving = self.saves.iter().map(|save| save.row);
                for row in self.saved.iter().copied().chain(saving) {
                    if query.seen.contains(&row) && !read.has(row) {
                        read.items.insert(0, row);
                    }
                }
            }
            None => self.saved.clear(),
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
        // Only what is on screen stays known. A row that came twice is kept once.
        let mut read = query.read;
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
        self.show(turn);
    }

    /// Takes an item the answer to request `number` brought, unless what is known of it is newer:
    /// learnt after that request was sent, and saved later. Returns whether it was taken.
    fn learn(&mut self, item: Item, number: u32, turn: &Turn<'_>) -> bool {
        let newer = self
            .known
            .get(&item.id)
            .is_some_and(|known| number <= known.after && item.is_older_than(&known.item));
        if !newer {
            let after = turn.out.last_number();
            self.known.insert(item.id, Known { item, after });
        }
        !newer
    }

    /// As [`Self::learn`], for an answer that has the item's groups too. The panel hears of it.
    pub(crate) fn learn_whole(&mut self, mut item: Item, number: u32, turn: &Turn<'_>) -> bool {
        let whole = Box::new(item.clone());
        if let Some(detail) = self.details.iter_mut().find(|detail| detail.row == item.id) {
            *detail = Detail {
                row: item.id,
                number: None,
                version: Some(item.version.clone()),
                failed: None,
                groups: Some(item.groups.take()),
            };
        }
        let taken = self.learn(item, number, turn);
        if taken {
            self.news = Some(News::Is(whole));
        }
        taken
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

    /// Asks the person about deleting an item. `version` is the one the panel shows, when they are
    /// asked there.
    pub(crate) fn ask_delete(&mut self, row: Uuid, version: Option<String>, turn: &mut Turn<'_>) {
        if turn.config.can.delete && !self.is_deleting(row) {
            self.asked = Some((row, version));
            turn.effect(Effect::Ask {
                question: Question::DeleteRow,
            });
        }
    }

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
                let said = if status == 404 {
                    ITEM_GONE
                } else {
                    "The item was moved to the recycle bin."
                };
                self.item_gone(deletion.row, said, view, turn);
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

    /// Takes an item that no longer exists off the screen, says so, and reads the rows again.
    pub(crate) fn item_gone(
        &mut self,
        row: Uuid,
        said: &str,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let before = self.listed.items.len();
        self.listed.items.retain(|listed| *listed != row);
        if self.listed.items.len() < before {
            self.listed.total = self.listed.total.saturating_sub(1);
        }
        self.listed.pinned.retain(|pinned| *pinned != row);
        self.saves.retain(|save| save.row != row);
        self.saved.remove(&row);
        self.deletions.retain(|deletion| deletion.row != row);
        self.to_show.retain(|saved| *saved != row);
        self.news = Some(News::Gone(row));
        turn.say(said);
        self.read(view, turn);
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

/// Whether a row comes more than once.
fn repeats(rows: &[Uuid]) -> bool {
    rows.iter().collect::<BTreeSet<_>>().len() < rows.len()
}

/// The field of the item itself with this column, unless it is hidden.
fn visible_field(resolved: &ResolvedType, column: Uuid) -> Option<&ResolvedField> {
    let mut fields = resolved.root.fields.iter();
    fields.find(|field| field.column.id == column && !field.uses.hidden)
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
