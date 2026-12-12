//! What the page and this client say to each other, as the types that JSON reads and writes.
//!
//! The page sends an [`Event`] and receives an [`Update`]. The update says what to draw and lists
//! the [`Effect`]s the page must carry out in order, among them the [`Request`]s it sends to the
//! server. A request names no address: the page turns it into one.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use table_core::{Chips, Condition, Filter, Kanban, ResolvedType, SortKey, ViewMode, ViewRecord};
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
}

/// What the page should show and do after one event.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Update {
    /// The screens to draw again, or `None` when nothing on screen changed.
    pub screen: Option<Screen>,
    /// What the page must do, in order.
    pub effects: Vec<Effect>,
}

/// The parts of the page to draw again.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Screen {
    /// The view bar and its menus.
    pub views: ViewsScreen,
    /// The rows of the table, or the chips or kanban that replace it.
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

/// The rows of the table. Its contents are added with the rows.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RowsScreen {}

/// The item panel. Its contents are added with the panel.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PanelScreen {}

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusTarget {
    /// The view bar.
    Views,
    /// The rows.
    Rows,
    /// The item panel.
    Panel,
}
