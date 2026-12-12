//! What the page and this client say to each other, as the types that JSON reads and writes.
//!
//! The page sends an [`Event`] and receives an [`Update`]. The update says what to draw and lists
//! the [`Effect`]s the page must carry out in order, among them the [`Request`]s it sends to the
//! server. A request names no address: the page turns it into one.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use table_core::{Filter, ResolvedType, SortKey, ViewRecord};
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
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The server answered request `number`. `status` is 0 when the server could not be reached.
    Answered {
        /// The number the request was sent under.
        number: u32,
        /// The HTTP status of the answer, or 0.
        status: u16,
        /// The answer's JSON body.
        body: Value,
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

/// The view bar and its menus. Its contents are added with the views.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ViewsScreen {}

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
    /// Start the timer that saves a change once the person has stopped typing.
    StartSaveTimer {
        /// The delay in milliseconds.
        ms: u32,
    },
    /// Cancel the save timer.
    StopSaveTimer,
    /// Remember which view the page shows, so a change still waiting to be saved goes to that
    /// view even after the person opens another. `None` when no view is shown.
    Remember {
        /// The view's identifier, if it has one.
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
    /// The viewer's IANA time zone, for relative dates.
    pub tz: String,
}

/// A question the page asks the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Question {
    /// Changes will be lost if the page moves on.
    Discard,
    /// Deletes an item.
    DeleteRow,
    /// Deletes a shared view.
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
