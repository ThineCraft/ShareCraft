//! The side panel in which one item is made, read and changed.
//!
//! What the person typed leaves the panel in two ways only: the server stored it, or they agreed
//! to drop it. Everything else keeps it on screen with a message. Two of the panel's facts stand
//! in the way of a save: that someone else saved the item (`conflict`), and that the item can't be
//! saved from this page at all (`blocked`), because it was deleted or the list's fields changed.
//! The server doesn't notice that a form has old fields: it drops their values and reports
//! success. So the version of the type in each answer is compared with the page's. That version
//! stays the same when a parent type changes, so after each save the stored item is compared with
//! what was sent too.
//!
//! Changing the form is in `edit`, saving it in `saves`, comparing it with what the server holds
//! in `stored`, and what the page draws in `screen`.

use serde::Deserialize;
use serde_json::Value;
use table_core::{FormModel, ViewRecord};
use uuid::Uuid;

use crate::answers::{error_code, refusal, succeeded, take};
use crate::protocol::{Config, Effect, Event, Question, Request};
use crate::rows::{ITEM_GONE, Item, News, RowSession};
use crate::table::Session;
use crate::views::Turn;
use saves::{NO_ANSWER, Save};
use stored::{not_stored, same};

mod edit;
mod saves;
mod screen;
mod stored;

const TYPE_CHANGED: &str =
    "This list’s fields have changed. Copy what you typed, then reload the page.";
const TYPE_CHANGED_READ_ONLY: &str =
    "This list’s fields have changed. Reload the page to see them.";
const DELETED: &str =
    "This item was deleted, so it can’t be saved. Copy what you typed before you close it.";

/// What takes the place of the panel's contents.
#[derive(Clone, Copy, Debug)]
enum Next {
    /// Nothing: the panel closes.
    Close,
    /// A form for a new item.
    New,
    /// This item.
    Row(Uuid),
    /// The stored version of the same item.
    Reload,
}

/// A request for the item in the panel.
#[derive(Debug)]
struct Load {
    number: u32,
    /// What the form held when a reload was agreed to. If it holds something else by the time the
    /// item is here, that was typed since, and stays.
    agreed: Option<Value>,
}

/// The answer to one of the panel's requests.
#[derive(Debug)]
struct Answer {
    number: u32,
    status: u16,
    body: Value,
}

/// The contents of the panel.
#[derive(Debug)]
struct Panel {
    /// The item, or `None` until it is saved for the first time.
    row: Option<Uuid>,
    title: String,
    /// The form, or `None` until the item is read.
    form: Option<FormModel>,
    /// What the form saves when nothing in it was changed.
    clean: Value,
    /// The item as it was stored by a save that met a changed type. What the form holds beyond it
    /// is not stored, and can't be from this page.
    partly: Option<Value>,
    load: Option<Load>,
    save: Save,
    /// What was asked for during the save, for when it has succeeded.
    next: Option<Next>,
    /// The saves of this version without an answer. The server may have stored one of them.
    unanswered: Vec<FormModel>,
    conflict: Option<String>,
    /// Why the item can't be saved any more.
    blocked: Option<String>,
    message: Option<String>,
    /// What a type change left to correct in the item, as the server reports it.
    flags: Vec<Flag>,
}

/// One thing a type change left to correct in an item: `unconverted` (with the old value),
/// `required` or `unique`.
#[derive(Clone, Debug, Deserialize)]
struct Flag {
    column: Uuid,
    reason: String,
    #[serde(default)]
    old: Value,
}

impl Panel {
    fn new(row: Option<Uuid>, title: String) -> Self {
        Self {
            row,
            title,
            form: None,
            clean: Value::Null,
            partly: None,
            load: None,
            save: Save::None,
            next: None,
            unanswered: Vec::new(),
            conflict: None,
            blocked: None,
            message: None,
            flags: Vec::new(),
        }
    }

    /// Shows `form` as what is stored, or as the defaults of a new item.
    fn fill(&mut self, form: FormModel, outdated: bool, config: &Config) {
        self.clean = form.to_input();
        self.form = Some(form);
        self.partly = None;
        self.unanswered.clear();
        self.conflict = None;
        self.message = None;
        self.blocked = None;
        self.flags.clear();
        if outdated {
            self.block_changed_type(config);
        }
    }

    /// Notes why the item can't be saved any more. An older message matters less, except the
    /// warning that a save may have gone through: without it the person could enter the item twice.
    fn block(&mut self, reason: String) {
        if self.message.as_deref() != Some(NO_ANSWER) {
            self.message = None;
        }
        self.blocked = Some(reason);
    }

    /// Notes that the list's fields changed, unless another reason is shown already.
    fn block_changed_type(&mut self, config: &Config) {
        if self.blocked.is_none() {
            let sentence = if self.is_read_only(config) {
                TYPE_CHANGED_READ_ONLY
            } else {
                TYPE_CHANGED
            };
            self.block(sentence.to_owned());
        }
    }

    fn is_read_only(&self, config: &Config) -> bool {
        !match self.row {
            Some(_) => config.can.edit,
            None => config.can.add,
        }
    }

    fn is_saving(&self) -> bool {
        !matches!(self.save, Save::None)
    }

    /// Whether the form holds something that isn't stored.
    fn is_dirty(&self) -> bool {
        match (&self.form, &self.partly) {
            (Some(form), Some(stored)) => !not_stored(form, stored).is_empty(),
            (Some(form), None) => !same(&form.to_input(), &self.clean),
            (None, _) => false,
        }
    }
}

/// The item panel, open or not.
#[derive(Debug)]
pub(crate) struct PanelSession {
    open: Option<Panel>,
    /// What the person was asked about dropping their changes for.
    asked: Option<Next>,
    /// Grows when the form must be drawn again, also from one item to the next.
    revision: u32,
    /// Whether an answer showed that the list's type has changed since the page read it.
    outdated: bool,
}

impl PanelSession {
    pub(crate) fn new() -> Self {
        Self {
            open: None,
            asked: None,
            revision: 0,
            outdated: false,
        }
    }

    /// Handles an event of the page, or an answer to one of the panel's requests.
    pub(crate) fn handle(
        &mut self,
        event: Event,
        rows: &mut RowSession,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        match event {
            Event::Answered {
                number,
                status,
                body,
            } => {
                let answer = Answer {
                    number,
                    status,
                    body,
                };
                self.answered(answer, rows, view, turn);
            }
            Event::OpenRow { row } => {
                let shown = self.open.as_ref().is_some_and(|panel| {
                    panel.row == Some(row) && (panel.form.is_some() || panel.load.is_some())
                });
                if !shown && rows.is_usable(row) {
                    self.go(Next::Row(row), rows, turn);
                }
            }
            Event::NewRow {} if turn.config.can.add => self.go(Next::New, rows, turn),
            Event::ClosePanel {} => self.go(Next::Close, rows, turn),
            Event::ReloadPanel {} => {
                let ready = |panel: &Panel| {
                    panel.row.is_some() && panel.load.is_none() && !panel.is_saving()
                };
                if self.open.as_ref().is_some_and(ready) {
                    self.go(Next::Reload, rows, turn);
                }
            }
            Event::Confirmed {
                question: Question::Discard,
            } => {
                if let Some(next) = self.asked.take() {
                    self.start(next, rows, turn);
                }
            }
            Event::DeletePanelRow {} => {
                let panel = self.open.as_ref().filter(|panel| !panel.is_saving());
                let form = panel.and_then(|panel| panel.form.as_ref());
                if let Some((row, version)) =
                    form.and_then(|form| form.id.zip(form.version.clone()))
                {
                    rows.ask_delete(row, Some(version), turn);
                }
            }
            Event::SavePanel {} => self.save(turn.config),
            event => self.edit(event, turn.config),
        }
    }

    // Opening and closing.

    /// Goes on to `next`. A save is waited for, and the person is asked before changes are lost.
    fn go(&mut self, next: Next, rows: &RowSession, turn: &mut Turn<'_>) {
        match &mut self.open {
            Some(panel) if panel.is_saving() => panel.next = Some(next),
            Some(panel) if panel.is_dirty() => {
                self.asked = Some(next);
                turn.effect(Effect::Ask {
                    question: Question::Discard,
                });
            }
            _ => self.start(next, rows, turn),
        }
    }

    fn start(&mut self, next: Next, rows: &RowSession, turn: &mut Turn<'_>) {
        let config = turn.config;
        match next {
            Next::Close => self.open = None,
            Next::New => {
                let mut panel = Panel::new(None, String::new());
                let form = FormModel::new(&config.resolved, None, None);
                panel.fill(form, self.outdated, config);
                self.open = Some(panel);
                self.redraw();
            }
            Next::Row(row) => {
                let mut panel = Panel::new(Some(row), rows.title(row, &config.resolved));
                panel.load = Some(Load::send(row, None, turn));
                self.open = Some(panel);
                self.redraw();
            }
            Next::Reload => {
                if let Some(panel) = &mut self.open
                    && let Some(row) = panel.row
                {
                    let agreed = panel.form.as_ref().map(FormModel::to_input);
                    panel.load = Some(Load::send(row, agreed, turn));
                    panel.message = None;
                }
            }
        }
    }

    /// Builds the open form again for the type in `config`, keeping what was typed.
    pub(crate) fn retype(&mut self, config: &Config) {
        self.outdated = false;
        let Some(panel) = &mut self.open else {
            return;
        };
        if let Some(form) = &panel.form {
            let (input, version) = (form.to_input(), form.version.clone());
            panel.form = Some(FormModel::new(&config.resolved, Some(&input), version));
        }
        panel.blocked = None;
        self.redraw();
    }

    fn redraw(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    /// Shows an item as the server holds it.
    fn show(&mut self, item: &Item, config: &Config) {
        self.outdated |= item.has_newer_type(&config.resolved);
        if let Some(panel) = &mut self.open {
            let version = Some(item.version.clone());
            let form = FormModel::new(&config.resolved, Some(&item.json()), version);
            panel.title = item.title(&config.resolved);
            panel.fill(form, self.outdated, config);
            self.redraw();
        }
    }

    // Answers.

    fn answered(
        &mut self,
        answer: Answer,
        rows: &mut RowSession,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        // An answer for a panel that was closed or shows another item is late.
        let Some(panel) = &mut self.open else {
            return;
        };
        if let Some(sent) = panel.save.answered(answer.number) {
            self.save_answered(*sent, answer, rows, view, turn);
            return;
        }
        let Answer {
            number,
            status,
            mut body,
        } = answer;
        let Some((load, row)) = panel
            .load
            .take_if(|load| load.number == number)
            .zip(panel.row)
        else {
            return;
        };
        let flags: Vec<Flag> = take(&mut body, "flags").unwrap_or_default();
        if let Some(item) = Item::read(&mut body).filter(|_| succeeded(status)) {
            if !rows.learn_whole(item.clone(), number, turn) {
                // It was read before a save whose answer is here already.
                panel.load = Some(Load::send(row, load.agreed, turn));
            } else if load.agreed == panel.form.as_ref().map(FormModel::to_input) {
                self.show(&item, turn.config);
                if let Some(shown) = &mut self.open {
                    shown.flags = flags;
                }
            }
        } else if status == 404 {
            rows.item_gone(row, ITEM_GONE, view, turn);
        } else {
            let resolved = &turn.config.resolved;
            panel.message = Some(refusal(status, &error_code(&body), &body, resolved));
        }
    }

    /// Takes what the rows learnt. A panel without changes follows the item; one with changes
    /// keeps them.
    pub(crate) fn hear(&mut self, news: News, config: &Config) {
        match news {
            News::Is(item) => {
                self.outdated |= item.has_newer_type(&config.resolved);
                let Some(panel) = &mut self.open else {
                    return;
                };
                let follows = panel.row == Some(item.id)
                    && !matches!(panel.save, Save::Out { .. })
                    && panel
                        .form
                        .as_ref()
                        .is_some_and(|form| form.version.as_ref() != Some(&item.version))
                    && !panel.is_dirty();
                if follows {
                    self.show(&item, config);
                } else if self.outdated {
                    panel.block_changed_type(config);
                }
            }
            News::Gone(row) => {
                let Some(panel) = self.open.as_mut().filter(|panel| panel.row == Some(row)) else {
                    return;
                };
                if panel.is_dirty() {
                    panel.stop_saving();
                    panel.load = None;
                    panel.conflict = None;
                    panel.block(DELETED.to_owned());
                } else {
                    self.open = None;
                }
            }
        }
    }
}

impl Load {
    fn send(row: Uuid, agreed: Option<Value>, turn: &mut Turn<'_>) -> Self {
        let request = Request::GetRow { id: row };
        Self {
            number: turn.out.send(Session::Panel, request, false),
            agreed,
        }
    }
}
