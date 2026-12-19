//! What the page and this client say to each other, as the types that JSON reads and writes.
//!
//! The page sends an [`Event`] and receives an update: `{"screen": ..., "effects": [...]}`. The
//! [`Screen`] says what to draw, and is `null` when nothing on screen changed. The [`Effect`]s are
//! what the page must carry out in order, among them the [`Request`]s it sends to the server. A
//! request names no address: the page turns it into one.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use table_core::{
    Chips, ColumnRecord, Condition, Filter, FormModel, Kanban, Place, ResolvedType, SortKey,
    ViewMode, ViewRecord,
};
use uuid::Uuid;

/// The list as the page resolved it, and what this person may do with it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Config {
    /// The list's fields and content type, as the server resolved them.
    pub resolved: ResolvedType,
    /// What this person may do.
    pub can: Can,
    /// Today's date in the viewer's time zone, written `YYYY-MM-DD`. Rust never reads the clock.
    pub today: String,
}

/// What this person may do with a list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Can {
    /// Whether they may add items.
    pub add: bool,
    /// Whether they may change items.
    pub edit: bool,
    /// Whether they may delete items.
    pub delete: bool,
    /// Whether they may change shared views and the list's default view.
    pub manage: bool,
}

/// Something that happened on the page. An event that cannot be read, or is not known, changes
/// nothing.
///
/// Beside its own fields every event carries `new_id`, a fresh identifier made by the page. It is
/// used when the event makes the client create a view.
///
/// As JSON it is an object whose `event` names the variant, read with [`table_core::read_tagged`].
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// The server answered request `number`. `status` is 0 when the server could not be reached.
    Answered {
        /// The number the request was sent under.
        number: u32,
        /// The HTTP status of the answer, or 0.
        status: u16,
        /// The answer's JSON body; `null` when the answer has none.
        #[serde(default)]
        body: Value,
    },
    /// The page is ready. Asks for the list's views.
    Started {
        /// The view this browser showed last, if any.
        remembered: Option<Uuid>,
    },
    /// The save timer fired.
    SaveTimer {},
    /// The page is being left or hidden.
    Leaving {},
    /// Save again what failed, or load the views again if that failed.
    RetrySave {},
    /// Open a view.
    OpenView {
        /// A shared view, or one of the person's own; `None` for All items.
        id: Option<Uuid>,
    },
    /// Filter a column.
    SetFilter {
        /// The column to filter.
        column: Uuid,
        /// The condition, or `None` to remove the column's filter.
        condition: Option<Condition>,
    },
    /// Remove every filter and sort.
    ClearAll {},
    /// Sort by a column: descending first, then ascending, then not at all.
    CycleSort {
        /// The column whose sort button was pressed.
        column: Uuid,
    },
    /// Give a column a fixed width.
    SetWidth {
        /// The column.
        column: Uuid,
        /// The width in pixels. It is rounded, and kept within the limits.
        px: f64,
    },
    /// Show the items as a table, as chips or in lanes.
    SetMode {
        /// The new presentation.
        mode: ViewMode,
    },
    /// Change how many rows a page shows.
    SetPageSize {
        /// 25, 50, 100 or 200.
        size: u16,
    },
    /// Pin an item above the others, or unpin it.
    TogglePin {
        /// The item.
        row: Uuid,
    },
    /// Apply the view editor.
    EditView {
        /// The view's name. Used only for a view the person made.
        name: Option<String>,
        /// The shown columns in order. The editor lists only the item's own visible fields; other
        /// columns of the view keep their place.
        columns: Vec<Uuid>,
        /// The chip settings, or `None` to leave them as they are.
        chips: Option<Chips>,
        /// The lane settings, or `None` to leave them as they are.
        kanban: Option<Kanban>,
    },
    /// Make a view of the person's own from the open one, and open it.
    NewView {
        /// Its name.
        name: String,
    },
    /// Go back to the shared view, or to all items.
    ResetView {},
    /// Keep the person's copy although the shared view or the list's fields changed.
    KeepMine {},
    /// Write the person's copy to its shared view.
    Publish {
        /// The shared view's name from now on.
        name: String,
    },
    /// As `Publish`, after the person agreed to replace a shared view that changed.
    PublishAnyway {
        /// The shared view's name from now on.
        name: String,
    },
    /// Make a shared view from the open one, and open it. `new_id` becomes its identifier.
    SaveAsShared {
        /// Its name.
        name: String,
    },
    /// Make the open shared view, or All items, the one that opens first for everyone.
    MakeDefault {},
    /// Delete the open view. The person is asked first.
    DeleteView {},
    /// The person agreed to a question. `PublishOver` is answered with `PublishAnyway` instead,
    /// which carries the name.
    Confirmed {
        /// The question that was asked.
        question: Question,
    },
    /// Show another page of rows. Lanes have no pages.
    GoToPage {
        /// The page, counted from 1. One past the end goes to the last.
        page: u32,
    },
    /// Show or hide the repeating groups of a row.
    ToggleDetails {
        /// The item.
        row: Uuid,
    },
    /// Edit a value in its cell. The page first finishes the cell it has open with `FinishCell`.
    /// While that one is being saved this one waits, and it doesn't open if that one is refused.
    StartCell {
        /// The item.
        row: Uuid,
        /// The column.
        column: Uuid,
    },
    /// Save the open cell. A value that did not change closes it, and one that can't be used
    /// leaves it open with the reason.
    FinishCell {
        /// The text as typed for text, numbers, currencies and dates; otherwise the value itself.
        value: Value,
        /// How the person finished.
        by: FinishBy,
    },
    /// Close the open cell without saving.
    CancelCell {},
    /// Move a card to a lane.
    DropCard {
        /// The card's item.
        row: Uuid,
        /// The lane's value; `None` for the lane of items without one.
        lane: Option<String>,
    },
    /// Show more cards of a lane.
    MoreCards {
        /// The lane's value.
        lane: Option<String>,
    },
    /// Delete an item. The person is asked first.
    DeleteRow {
        /// The item.
        row: Uuid,
    },
    /// Read the rows again, on the same page.
    Refresh {},
    /// Open an item of the rows in the panel. While the panel saves, this, `NewRow` and
    /// `ClosePanel` wait, and they are dropped if the save is refused. The person is asked first
    /// when changes would be lost.
    OpenRow {
        /// The item.
        row: Uuid,
    },
    /// Open the panel for a new item.
    NewRow {},
    /// Give a field of the panel a value: a choice, yes or no, people, or a lookup.
    SetValue {
        /// The field.
        place: Place,
        /// The value itself, or `null` for none.
        value: Value,
    },
    /// Text typed into a text, number, currency or date field of the panel.
    SetTyped {
        /// The field.
        place: Place,
        /// All of its text. For a date with a time, the moment with its time zone.
        text: String,
    },
    /// Add an empty entry at the end of a repeating group.
    AddEntry {
        /// The group.
        group: Uuid,
        /// The key of the entry that holds the group, or `None` at the top of the item.
        parent: Option<String>,
    },
    /// Move an entry within its group.
    MoveEntry {
        /// The entry's key.
        key: String,
        /// Its new position, counted from 0.
        to: usize,
    },
    /// Remove an entry and all it holds. Nothing is stored until the item is saved.
    RemoveEntry {
        /// The entry's key.
        key: String,
    },
    /// Save the item in the panel.
    SavePanel {},
    /// Close the panel. The person is asked first when changes would be lost.
    ClosePanel {},
    /// Take the stored version of the item in the panel. The person is asked first when changes
    /// would be lost. Also tries again when the item could not be read.
    ReloadPanel {},
    /// Delete the item in the panel. The person is asked first.
    DeletePanelRow {},
}

/// How a person finished editing a cell. Both save it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishBy {
    /// They pressed Enter.
    Enter,
    /// The focus left the cell.
    Leave,
}

/// The parts of the page to draw again.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Screen {
    /// The view bar and its menus.
    pub views: ViewsScreen,
    /// The table, or the chips or lanes that replace it.
    pub rows: RowsScreen,
    /// The item panel, when one is open.
    pub panel: Option<PanelScreen>,
}

/// The view bar and its menus.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ViewsScreen {
    /// Whether the views are loaded. Until they are, the other fields hold an unchanged
    /// All items with an empty title, menu and command list.
    pub state: LoadState,
    /// The open view with the settings on screen: for a changed shared view, the person's copy.
    pub current: ViewRecord,
    /// The open view's name. A copy goes by its shared view's name.
    pub title: String,
    /// Whether the open view is the person's copy of a shared view or of All items.
    pub changed: bool,
    /// The views to choose from.
    pub menu: Menu,
    /// Why the open copy may be out of date, if it may be.
    pub note: Option<Note>,
    /// How many stored settings of the open view no longer fit the list and were left out.
    pub dropped: usize,
    /// How far the saves are, those of views no longer open included.
    pub save: SaveState,
    /// Whether leaving the page now could lose a change: a save failed, a request that changes
    /// views is out, or what is waiting is too large to send while the page closes.
    pub cannot_finish: bool,
    /// What the person may do with the open view.
    pub commands: Vec<Command>,
}

/// Whether a part of the page has its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadState {
    /// The data was asked for.
    Loading,
    /// The data is here.
    Ready,
    /// The data could not be read.
    Failed,
}

/// The views to choose from, in menu order.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Menu {
    /// All items, then the shared views.
    pub shared: Vec<MenuView>,
    /// The views this person made.
    pub own: Vec<MenuView>,
}

/// One view in the menu.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MenuView {
    /// What `OpenView` takes; `None` for All items.
    pub id: Option<Uuid>,
    /// Its name.
    pub name: String,
    /// Whether the person has a changed copy of it, marked with a star.
    pub changed: bool,
    /// Whether it opens first on this list.
    pub default: bool,
    /// Whether it is the open view.
    pub open: bool,
}

/// Why a copy may be out of date.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Note {
    /// The shared view changed since the copy was made, or the copy doesn't say what it was made
    /// from.
    SharedChanged,
    /// The same for a copy of All items and the list's visible fields.
    FieldsChanged,
}

/// How far the saves of the person's views are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveState {
    /// Every change is stored.
    Saved,
    /// A change is waiting to be sent.
    Waiting,
    /// A request is out.
    Saving,
    /// A save failed and waits for `RetrySave`.
    Failed,
}

/// Something the person may do with the open view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// Make a view of their own from it.
    NewView,
    /// Change its name in the view editor.
    Rename,
    /// Go back to the shared view or to all items.
    ResetView,
    /// Write their copy to its shared view.
    Publish,
    /// Make a shared view from it.
    SaveAsShared,
    /// Make it open first for everyone.
    MakeDefault,
    /// Delete it.
    DeleteView,
}

impl Command {
    /// Every command, in menu order.
    pub const ALL: [Self; 7] = [
        Self::NewView,
        Self::Rename,
        Self::ResetView,
        Self::Publish,
        Self::SaveAsShared,
        Self::MakeDefault,
        Self::DeleteView,
    ];
}

/// The rows as a table, as chips or in lanes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RowsScreen {
    /// Whether the rows match the open view. While they load, the rows read before stay on screen.
    /// After that failed they stay only if they were read with the same settings; otherwise there
    /// are none.
    pub state: LoadState,
    /// Why the rows could not be read, when that failed. Not set when it was the views that
    /// failed, since the view bar says so.
    pub message: Option<String>,
    /// The table's columns in order: the view's columns that are visible fields of the item itself.
    pub columns: Vec<HeadCell>,
    /// The page's rows. Empty in lanes, which hold their own cards.
    pub rows: Vec<Row>,
    /// The pinned rows, shown above the others on every page. Empty in lanes.
    pub pinned: Vec<Row>,
    /// How many items match, the pinned ones not counted.
    pub total: u64,
    /// The page on screen, counted from 1.
    pub page: u32,
    /// How many pages there are, at least 1.
    pub pages: u32,
    /// The number of the first row of the page, or 0 when it is empty.
    pub first: u64,
    /// The number of the last row of the page, or 0 when it is empty.
    pub last: u64,
    /// The rows whose repeating groups are shown.
    pub details: Vec<Details>,
    /// The cell being edited.
    pub cell: Option<CellEdit>,
    /// The lanes, when the view shows them.
    pub lanes: Option<Lanes>,
    /// The chips, when the view shows them.
    pub chips: Option<ChipList>,
}

/// One column of the table.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HeadCell {
    /// The column itself.
    pub column: ColumnRecord,
    /// Its width in pixels, or `None` to size itself.
    pub width: Option<u16>,
    /// How the rows are sorted by it, if they are.
    pub sort: Option<HeadSort>,
    /// Whether it has a filter.
    pub filtered: bool,
    /// Whether the rows can be sorted by it.
    pub sortable: bool,
    /// Whether the person may edit its values in their cells.
    pub editable: bool,
}

/// How the rows are sorted by a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct HeadSort {
    /// Whether larger values come first.
    pub descending: bool,
    /// The place among the sort keys, counted from 1.
    pub priority: usize,
}

/// One item, as a row or a card.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    /// The number shown beside it, which goes on across pages. Pinned rows and cards have none.
    pub number: Option<u64>,
    /// The item's identifier.
    pub id: Uuid,
    /// The version read.
    pub version: String,
    /// What the item goes by: the value of its first text field.
    pub title: String,
    /// The values by column identifier, as the server sends them.
    pub values: Map<String, Value>,
    /// What the person may do with it.
    pub commands: Vec<RowCommand>,
}

/// Something the person may do with a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowCommand {
    /// Show its repeating groups. Only in a table whose items can have some.
    Details,
    /// Change it in the item panel.
    Edit,
    /// See its earlier versions.
    History,
    /// Keep it above the others.
    Pin,
    /// Put it back among the others.
    Unpin,
    /// Delete it.
    Delete,
}

/// The repeating groups of a row.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Details {
    /// The item.
    pub row: Uuid,
    /// Whether the groups are here. Those read before stay while they are read again.
    pub state: LoadState,
    /// Why they could not be read, when that failed.
    pub message: Option<String>,
    /// The groups by identifier, as the server sends them.
    pub groups: Option<Value>,
}

/// The cell being edited.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CellEdit {
    /// The item.
    pub row: Uuid,
    /// The column.
    pub column: Uuid,
    /// The value it had when it was opened.
    pub value: Value,
    /// Why the value entered last was refused, if it was.
    pub reason: Option<String>,
    /// Whether the value is being saved. Until the answer is here the cell takes no input.
    pub saving: bool,
}

/// The items in lanes by the value of one field.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Lanes {
    /// The single-choice field.
    pub column: Uuid,
    /// Whether the person may move cards.
    pub movable: bool,
    /// The lanes in order. The last holds the items without a value.
    pub lanes: Vec<Lane>,
}

/// One lane.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Lane {
    /// The value of its cards, or `None` for the items without one.
    pub value: Option<String>,
    /// Its heading.
    pub label: String,
    /// The choice's colour, if it has one.
    pub colour: Option<String>,
    /// How many cards it has, those not shown included.
    pub total: usize,
    /// The cards shown. `MoreCards` shows more.
    pub cards: Vec<Row>,
}

/// The items as chips.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChipList {
    /// The column of each chip's label.
    pub label: Uuid,
    /// The column whose choice colours each chip, if any.
    pub colour: Option<Uuid>,
    /// The chips, pinned ones first. Each is of an item in `rows` or `pinned`.
    pub chips: Vec<Chip>,
}

/// One chip.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Chip {
    /// The item.
    pub row: Uuid,
    /// The label's value, as the server sends it; `null` when the item has none.
    pub label: Value,
    /// The choice that colours it, if the item has one.
    pub choice: Option<String>,
    /// That choice's colour, if it has one.
    pub colour: Option<String>,
}

/// The item panel.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PanelScreen {
    /// The item, or `None` for one that was never saved.
    pub row: Option<Uuid>,
    /// What the panel is for, such as "Edit item".
    pub heading: &'static str,
    /// What the item goes by, or an empty text for a new one.
    pub title: String,
    /// The form. `None` until the item is read; if that failed, `message` says why. Hidden fields
    /// are in it and marked so, for the page to leave out.
    pub form: Option<FormModel>,
    /// Whether the person may only look.
    pub read_only: bool,
    /// Whether the item is being saved. What is typed meanwhile is kept, but not part of the save.
    pub saving: bool,
    /// Whether closing the panel would lose something.
    pub dirty: bool,
    /// What the person must know about the item as a whole, such as why it was not saved.
    pub message: Option<String>,
    /// That someone else saved the item meanwhile. `ReloadPanel` takes their version.
    pub conflict: Option<String>,
    /// What a type change left to correct, each under its field.
    pub flags: Vec<FlagNote>,
    /// Grows when the fields or entries must be drawn again. It does not while the person types:
    /// then only the errors and the other parts of this screen may differ.
    pub revision: u32,
}

/// A sentence about one field of the item in the panel that needs correcting.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FlagNote {
    /// The column the sentence stands under.
    pub column: Uuid,
    /// What is wrong and what to do.
    pub text: String,
}

/// Something the page must do.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum Effect {
    /// Send `request` to the server under `number`. Its answer comes back as an `answered` event.
    /// `keepalive` lets it finish after the page is left.
    Send {
        /// The number the answer is matched by.
        number: u32,
        /// What to ask for. Boxed because it is much larger than the other effects.
        request: Box<Request>,
        /// Whether the request must finish after the page is left.
        keepalive: bool,
    },
    /// Start the timer that saves a change, or start it again if it is running. It sends
    /// `save_timer` when it fires.
    StartSaveTimer {
        /// The delay in milliseconds.
        ms: u32,
    },
    /// Cancel the save timer.
    StopSaveTimer,
    /// Remember, in this browser, the last view opened on this list, so it is the one shown next
    /// time. `None` for All items, and for a view the person did not choose, so that the list's
    /// default opens next time.
    Remember {
        /// The view's identifier; the shared view's for a copy of one.
        view: Option<Uuid>,
    },
    /// Ask the person a question and wait for the answer.
    Ask {
        /// The question to ask.
        question: Question,
    },
    /// Move keyboard focus to a part of the page.
    Focus {
        /// Where the focus goes.
        target: FocusTarget,
    },
    /// Read a short sentence aloud through the page's live region.
    Say {
        /// The sentence, already worded for the person.
        text: String,
    },
    /// Mark a row as the one just changed, so the page can show it.
    Highlight {
        /// The row's item identifier.
        row: Uuid,
    },
}

/// A request for the server. The page turns each into an address and a method.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum Request {
    /// The list's shared and personal views.
    LoadViews,
    /// The rows that match a view's settings, sent whole.
    RunQuery {
        /// The filters, sort keys and pinned items to run.
        body: QueryBody,
    },
    /// One item.
    GetRow {
        /// The item's identifier.
        id: Uuid,
    },
    /// A new item when `id` is `None`, otherwise the whole item.
    SaveRow {
        /// The item's identifier, or `None` for a new item.
        id: Option<Uuid>,
        /// The item's fields as the server stores them.
        body: Value,
    },
    /// Changes some fields of an item.
    PatchRow {
        /// The item's identifier.
        id: Uuid,
        /// The fields to change.
        body: Value,
    },
    /// Deletes an item, if it still has the version the page read.
    DeleteRow {
        /// The item's identifier.
        id: Uuid,
        /// The version the page read.
        version: String,
    },
    /// Creates or updates one of this person's own views.
    SaveOwnView {
        /// The view's identifier.
        id: Uuid,
        /// The view as it should be stored.
        view: ViewRecord,
        /// The version the page read, or `None` to create the view.
        version: Option<i32>,
    },
    /// Deletes one of this person's own views.
    DeleteOwnView {
        /// The view's identifier.
        id: Uuid,
    },
    /// Creates or updates a shared view.
    SaveSharedView {
        /// The view's identifier.
        id: Uuid,
        /// The view as it should be stored.
        view: ViewRecord,
        /// The shared views' version the page read.
        views_version: u32,
        /// The fingerprint the page read, when a copy is published over a changed shared view.
        base: Option<String>,
    },
    /// Deletes a shared view.
    DeleteSharedView {
        /// The view's identifier.
        id: Uuid,
        /// The shared views' version the page read.
        views_version: u32,
    },
    /// Sets or clears the list's default shared view.
    SetDefaultView {
        /// The default view, or `None` to clear it.
        view: Option<Uuid>,
        /// The shared views' version the page read.
        views_version: u32,
    },
}

/// The settings a query runs with. The page always sends all of them and never names a saved
/// view.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QueryBody {
    /// The filters, one per column.
    pub filters: Vec<Filter>,
    /// The sort keys in priority order.
    pub sort: Vec<SortKey>,
    /// The pinned items, in order.
    pub pinned: Vec<Uuid>,
    /// Matching, unpinned rows to skip.
    pub offset: i64,
    /// Matching, unpinned rows to return.
    pub limit: i64,
}

/// A question the page asks the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Question {
    /// Changes will be lost if the page moves on.
    Discard,
    /// Deletes an item.
    DeleteRow,
    /// Deletes the open view.
    DeleteView,
    /// Publishes a copy over a shared view that has changed since it was copied.
    PublishOver,
}

/// Where keyboard focus can be sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusTarget {
    /// The view bar.
    Views,
    /// The rows.
    Rows,
    /// The item panel.
    Panel,
    /// A field of the item panel.
    Field(Place),
}
