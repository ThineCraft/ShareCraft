//! The open view, and the saves that follow a person's changes.
//!
//! A change never touches a shared view: the first one makes the person's own copy, and later ones
//! update it. Each view being saved has its own [`Slot`] with the settings on screen beside those
//! last stored, so what still has to be saved is always the difference between the two, and a save
//! belongs to its view whichever view is open when the answer comes.
//!
//! The commands of the view menu are requests of their own, one at a time ([`Action`]). One that
//! is about to remove a view holds back that view's saves, so none can bring it back.

use serde::de::DeserializeOwned;
use serde_json::Value;
use table_core::{
    Filter, Kanban, MAX_COLUMN_WIDTH, MAX_PINNED_ITEMS, MAX_SORT_KEYS, MIN_COLUMN_WIDTH,
    ResolvedType, SortKey, ViewColumn, ViewMode, ViewRecord, check_view, chips_default,
    default_view, fields_fingerprint, fit_view, from_json, valid_name,
};
use uuid::Uuid;

use crate::protocol::{
    Can, Command, Config, Effect, Event, LoadState, Menu, MenuView, Note, Question, Request,
    SaveState, ViewsScreen,
};
use crate::table::{Outbox, Session};

/// How long after the last change a save follows.
const SAVE_DELAY_MS: u32 = 800;
/// The largest request body sent while the page is closing. Browsers allow about 64 KB in all.
const MAX_LEAVING_BYTES: usize = 60_000;

const BUSY: &str = "Wait until the last change is finished, then try again.";
const BAD_NAME: &str = "Enter a name of 1 to 120 characters. It can’t end with a dot or contain \
                        any of these: \" * : < > ? / \\ |";
const UNUSABLE: &str = "That setting can’t be used in this view.";
const PUBLISHED: &str = "The view was updated for everyone.";
const PUBLISHED_COPY_LEFT: &str =
    "The view was updated for everyone, but your own copy of it could not be removed.";
const NOT_REMOVED: &str = "Nothing was removed, and your changes are still here. Try again.";
const NAME_TAKEN: &str = "You already have a view with that name. Choose a different name.";
const ORIGINAL_GONE: &str = "The shared view was deleted. Your copy is kept as a view of your own.";

/// The most characters a view's name may have.
const MAX_NAME_CHARS: usize = 120;

/// Which view something belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    /// A shared view, or All items for `None`, together with this person's copy of it.
    Shared(Option<Uuid>),
    /// A view this person made.
    Own(Uuid),
}

impl Key {
    /// The identifier the page opens this view by; `None` for All items.
    fn id(self) -> Option<Uuid> {
        match self {
            Self::Shared(id) => id,
            Self::Own(id) => Some(id),
        }
    }
}

/// What the server holds of a view.
#[derive(Debug)]
struct Stored {
    version: i32,
    /// The settings, or `None` when another tab changed them and they are not known.
    view: Option<ViewRecord>,
}

/// How far the save of a view is.
#[derive(Debug)]
enum Step {
    /// Nothing is under way. If the view differs from what is stored, a save is due.
    Idle,
    /// The save timer is running.
    Waiting,
    /// A save of `sent` is out.
    Out { number: u32, sent: Box<ViewRecord> },
    /// The person's views are asked for, to find out how the server holds this one. `refused` is
    /// the name the server just refused, if it did.
    Finding {
        number: u32,
        refused: Option<String>,
    },
    /// The last save failed. The next one waits until the person asks for it.
    Failed,
}

/// One of this person's own views, or their copy of a shared one.
#[derive(Debug)]
struct Slot {
    key: Key,
    /// The settings on screen.
    view: ViewRecord,
    /// What the server holds, or `None` until the view is created.
    stored: Option<Stored>,
    /// Whether a create was sent and its outcome is unknown, so the server may hold the view
    /// although `stored` is empty. The server chose its identifier.
    unanswered: bool,
    /// While `stored` is empty, the name under which the server may hold the view or last did.
    last_name: Option<String>,
    step: Step,
    /// How many stored settings no longer fit the list and were left out.
    dropped: usize,
}

impl Slot {
    /// A view as the server holds it, fitted to the list.
    fn loaded(key: Key, view: &ViewRecord, version: i32, resolved: &ResolvedType) -> Self {
        let (view, dropped) = fit_view(view, resolved);
        Self {
            key,
            stored: Some(Stored {
                version,
                view: Some(view.clone()),
            }),
            view,
            unanswered: false,
            last_name: None,
            step: Step::Idle,
            dropped,
        }
    }

    /// A view the server doesn't hold yet.
    fn unstored(key: Key, view: ViewRecord, dropped: usize) -> Self {
        Self {
            key,
            view,
            stored: None,
            unanswered: false,
            last_name: None,
            step: Step::Idle,
            dropped,
        }
    }

    fn unsaved(&self) -> bool {
        self.stored
            .as_ref()
            .is_none_or(|stored| stored.view.as_ref() != Some(&self.view))
    }

    /// Whether an answer about this view is awaited.
    fn is_out(&self) -> bool {
        matches!(self.step, Step::Out { .. } | Step::Finding { .. })
    }

    /// Sends the settings on screen. A view that must be created waits for an identifier.
    ///
    /// After a create whose outcome is unknown, an ordinary view is looked for first. A copy is
    /// created again instead: the server keeps one, and answers with the one it has.
    fn save(&mut self, turn: &mut Turn<'_>) {
        let version = self.stored.as_ref().map(|stored| stored.version);
        if self.unanswered && matches!(self.key, Key::Own(_)) {
            self.find(None, turn);
            return;
        }
        if version.is_none() && !self.unanswered {
            let Some(id) = turn.new_id.take() else {
                return;
            };
            self.view.id = id;
        }
        let number = turn.send(Request::SaveOwnView {
            id: self.view.id,
            view: self.view.clone(),
            version,
        });
        self.step = Step::Out {
            number,
            sent: Box::new(self.view.clone()),
        };
    }

    fn find(&mut self, refused: Option<String>, turn: &mut Turn<'_>) {
        let number = turn.send(Request::LoadViews);
        self.step = Step::Finding { number, refused };
    }

    /// Takes what the server holds of this view. Its settings on screen stay, so that what
    /// differs is saved next.
    fn take_stored(&mut self, version: i32, view: ViewRecord) {
        self.view.id = view.id;
        self.view.parent = view.parent;
        self.view.auto = view.auto;
        if !view.auto {
            self.view.base.clone_from(&view.base);
        }
        self.stored = Some(Stored {
            version,
            view: Some(view),
        });
        self.unanswered = false;
        self.last_name = None;
        self.step = Step::Idle;
    }

    /// Whether `view`, which no other slot holds, is this one as the server has it.
    fn is_held_as(&self, view: &ViewRecord) -> bool {
        if self.stored.is_some() {
            view.id == self.view.id
        } else if view.auto {
            self.view.auto && view.parent == self.view.parent
        } else {
            self.last_name.as_ref() == Some(&view.name)
        }
    }

    /// The bytes of the body `{"view":...,"version":...}` that would save this view.
    fn body_bytes(&self) -> usize {
        let view = serde_json::to_string(&self.view).map_or(0, |text| text.len());
        let version = match &self.stored {
            Some(stored) => stored.version.to_string().len(),
            None => "null".len(),
        };
        r#"{"view":,"version":}"#.len() + view + version
    }
}

/// A command of the view menu that needs the server.
#[derive(Debug)]
struct Action {
    work: Work,
    /// The view whose saves are held back meanwhile, if any.
    holds: Option<Key>,
    /// The number of its request, or `None` until that can be sent.
    number: Option<u32>,
    /// Whether the held view was looked for, because the server may hold it unknown to the page.
    looked: bool,
}

impl Action {
    fn new(work: Work, holds: Option<Key>) -> Self {
        Self {
            work,
            holds,
            number: None,
            looked: false,
        }
    }
}

#[derive(Debug)]
enum Work {
    /// Writes the person's copy over its shared view, if that still has the fingerprint `base`.
    Publish { sent: ViewRecord, base: String },
    /// Deletes the held view, which is the person's own or their copy. After publishing,
    /// `published` is the fingerprint of the settings everyone now has.
    RemoveOwn { published: Option<String> },
    /// Deletes a shared view.
    RemoveShared { id: Uuid },
    /// Creates a view of the person's own.
    NewView { view: ViewRecord },
    /// Creates a shared view.
    NewShared { view: ViewRecord },
    /// Sets or clears the list's default view.
    MakeDefault { view: Option<Uuid> },
}

#[derive(Debug)]
enum Load {
    /// The views have not been asked for.
    Start,
    /// The request of this number is out.
    Asked(u32),
    Failed,
    Ready,
}

/// What one event gives the views to work with.
pub(crate) struct Turn<'a> {
    config: &'a Config,
    pub(crate) out: &'a mut Outbox,
    /// A fresh identifier made by the page, until it is used.
    new_id: Option<Uuid>,
    /// Whether requests must finish after the page is left.
    keepalive: bool,
    /// Whether the event opened a view.
    opened: bool,
}

impl<'a> Turn<'a> {
    pub(crate) fn new(config: &'a Config, out: &'a mut Outbox, new_id: Option<Uuid>) -> Self {
        Self {
            config,
            out,
            new_id,
            keepalive: false,
            opened: false,
        }
    }

    fn send(&mut self, request: Request) -> u32 {
        self.out.send(Session::Views, request, self.keepalive)
    }

    fn effect(&mut self, effect: Effect) {
        self.out.effects.push(effect);
    }

    fn say(&mut self, text: impl Into<String>) {
        self.effect(Effect::Say { text: text.into() });
    }
}

/// What an event did to the views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use]
pub(crate) struct Outcome {
    /// Whether the rows on screen no longer match the open view, so they must be read again.
    pub(crate) reload: bool,
}

/// The list's views and the one that is open.
#[derive(Debug)]
pub(crate) struct ViewSession {
    load: Load,
    /// The view this browser showed last.
    remembered: Option<Uuid>,
    /// The shared views as stored. They are fitted to the list when shown, since fingerprints are
    /// of what is stored.
    shared: Vec<ViewRecord>,
    default_view: Option<Uuid>,
    views_version: u32,
    /// This person's own views and copies, newest first.
    slots: Vec<Slot>,
    open: Key,
    action: Option<Action>,
    /// The view the person was asked about deleting.
    asked: Option<Key>,
}

impl ViewSession {
    pub(crate) fn new() -> Self {
        Self {
            load: Load::Start,
            remembered: None,
            shared: Vec::new(),
            default_view: None,
            views_version: 0,
            slots: Vec::new(),
            open: Key::Shared(None),
            action: None,
            asked: None,
        }
    }

    /// Handles an event of the page. Until the views are loaded, only those that load them count.
    pub(crate) fn handle(&mut self, event: Event, turn: &mut Turn<'_>) -> Outcome {
        self.turn(turn, |views, turn| match (&views.load, event) {
            (Load::Ready, event) => views.act(event, turn),
            (Load::Start | Load::Failed, Event::Started { remembered }) => {
                views.remembered = remembered;
                views.ask_for_views(turn);
            }
            (Load::Failed, Event::RetrySave {}) => views.ask_for_views(turn),
            _ => {}
        })
    }

    /// Handles the answer to request `number`, whose `status` is 0 when there was none.
    pub(crate) fn answered(
        &mut self,
        number: u32,
        status: u16,
        body: Value,
        turn: &mut Turn<'_>,
    ) -> Outcome {
        self.turn(turn, |views, turn| {
            if matches!(views.load, Load::Asked(asked) if asked == number) {
                views.loaded(status, body, turn);
            } else if views
                .action
                .as_ref()
                .is_some_and(|action| action.number == Some(number))
            {
                views.action_answered(status, body, turn);
            } else {
                views.slot_answered(number, status, body, turn);
            }
        })
    }

    /// Runs one step, sends what has become due, and compares what the rows depend on.
    fn turn(
        &mut self,
        turn: &mut Turn<'_>,
        step: impl FnOnce(&mut Self, &mut Turn<'_>),
    ) -> Outcome {
        let resolved = &turn.config.resolved;
        let before = self.shown(resolved);
        step(self, turn);
        if !matches!(self.load, Load::Ready) {
            return Outcome::default();
        }
        self.advance_action(turn);
        if self.shown(resolved).is_none() {
            self.open_view(self.home(), false, turn);
        }
        self.send_saves(turn);
        let same_rows = match (before, self.shown(resolved)) {
            (Some((before, _)), Some((after, _))) => {
                before.filters == after.filters
                    && before.sort == after.sort
                    && before.pinned == after.pinned
                    && before.page_size == after.page_size
                    && before.mode == after.mode
            }
            _ => false,
        };
        Outcome {
            reload: turn.opened || !same_rows,
        }
    }

    // Loading, and looking views up.

    fn ask_for_views(&mut self, turn: &mut Turn<'_>) {
        self.load = Load::Asked(turn.send(Request::LoadViews));
    }

    fn loaded(&mut self, status: u16, mut body: Value, turn: &mut Turn<'_>) {
        let own = own_views(&mut body);
        let (true, Some(own), true) = (succeeded(status), own, self.read_shared(&mut body)) else {
            self.load = Load::Failed;
            return;
        };
        self.slots = own
            .iter()
            .map(|(view, version)| {
                let key = if view.auto {
                    Key::Shared(view.parent)
                } else {
                    Key::Own(view.id)
                };
                Slot::loaded(key, view, *version, &turn.config.resolved)
            })
            .collect();
        self.load = Load::Ready;
        let remembered = self.remembered.and_then(|id| self.find(Some(id)));
        self.open_view(
            remembered.unwrap_or_else(|| self.home()),
            remembered.is_some(),
            turn,
        );
    }

    /// Reads the shared views, the default and their version from an answer. Changes nothing and
    /// returns false when they are not all there.
    fn read_shared(&mut self, body: &mut Value) -> bool {
        let (Some(shared), Some(default_view), Some(version)) = (
            take(body, "shared"),
            take(body, "default_view"),
            take(body, "views_version"),
        ) else {
            return false;
        };
        self.shared = shared;
        self.default_view = default_view;
        self.views_version = version;
        true
    }

    fn shared_view(&self, id: Uuid) -> Option<&ViewRecord> {
        self.shared.iter().find(|view| view.id == id)
    }

    fn slot(&self, key: Key) -> Option<&Slot> {
        self.slots.iter().find(|slot| slot.key == key)
    }

    fn slot_mut(&mut self, key: Key) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|slot| slot.key == key)
    }

    /// The view the page calls `id`. A copy is found under its own identifier too, and so is a
    /// view under the one it had before it was sent to be created.
    fn find(&self, id: Option<Uuid>) -> Option<Key> {
        let Some(id) = id else {
            return Some(Key::Shared(None));
        };
        if self.shared_view(id).is_some() {
            return Some(Key::Shared(Some(id)));
        }
        self.slots
            .iter()
            .find(|slot| slot.view.id == id || slot.key == Key::Own(id))
            .map(|slot| slot.key)
    }

    /// The view that opens when the person has chosen none: the list's default, else All items.
    fn home(&self) -> Key {
        Key::Shared(
            self.default_view
                .filter(|id| self.shared_view(*id).is_some()),
        )
    }

    /// A shared view, or All items, as everyone sees it, and how many of its settings no longer
    /// fit the list.
    fn original(&self, id: Option<Uuid>, resolved: &ResolvedType) -> Option<(ViewRecord, usize)> {
        match id {
            Some(id) => self.shared_view(id).map(|view| fit_view(view, resolved)),
            None => Some((default_view(resolved), 0)),
        }
    }

    /// The fingerprint a copy of a shared view, or of All items, is compared with.
    fn fingerprint(&self, id: Option<Uuid>, resolved: &ResolvedType) -> Option<String> {
        match id {
            Some(id) => self.shared_view(id).map(ViewRecord::fingerprint),
            None => Some(fields_fingerprint(resolved)),
        }
    }

    /// The open view's settings as the person sees them, and how many were dropped. `None` when
    /// the open view no longer exists.
    fn shown(&self, resolved: &ResolvedType) -> Option<(ViewRecord, usize)> {
        match (self.slot(self.open), self.open) {
            (Some(slot), _) => Some((slot.view.clone(), slot.dropped)),
            (None, Key::Shared(id)) => self.original(id, resolved),
            (None, Key::Own(_)) => None,
        }
    }

    /// Why the open copy may be out of date. Views made on purpose have no note.
    fn note(&self, resolved: &ResolvedType) -> Option<Note> {
        let (Key::Shared(id), Some(slot)) = (self.open, self.slot(self.open)) else {
            return None;
        };
        let current = self.fingerprint(id, resolved)?;
        (slot.view.base != Some(current)).then_some(if id.is_some() {
            Note::SharedChanged
        } else {
            Note::FieldsChanged
        })
    }

    fn allows(&self, command: Command, can: Can) -> bool {
        let slot = self.slot(self.open);
        match (command, self.open) {
            (Command::NewView, _) => true,
            (Command::Rename, key) => matches!(key, Key::Own(_)),
            (Command::ResetView, Key::Shared(_)) => slot.is_some(),
            (Command::ResetView, Key::Own(_)) => slot
                .and_then(|slot| slot.view.parent)
                .is_some_and(|parent| self.shared_view(parent).is_some()),
            (Command::Publish, Key::Shared(Some(id))) => {
                can.manage && slot.is_some() && self.shared_view(id).is_some()
            }
            (Command::SaveAsShared, _) => can.manage,
            (Command::MakeDefault, Key::Shared(id)) => can.manage && id != self.default_view,
            (Command::DeleteView, Key::Own(_)) => true,
            (Command::DeleteView, Key::Shared(Some(id))) => {
                can.manage && self.shared_view(id).is_some()
            }
            (Command::Publish | Command::MakeDefault | Command::DeleteView, _) => false,
        }
    }

    // Events.

    fn act(&mut self, event: Event, turn: &mut Turn<'_>) {
        let can = turn.config.can;
        match event {
            Event::Started { .. } | Event::Answered { .. } => {}
            Event::SaveTimer {} => {
                self.stop_waiting();
            }
            Event::Leaving {} => {
                turn.keepalive = true;
                self.settle(turn);
            }
            Event::RetrySave {} => {
                for slot in &mut self.slots {
                    if matches!(slot.step, Step::Failed) {
                        slot.step = Step::Idle;
                    }
                }
            }
            Event::OpenView { id } => {
                if let Some(key) = self.find(id) {
                    self.open_view(key, true, turn);
                }
            }
            Event::NewView { name } => {
                if let Some(view) = self.copied(&name, turn) {
                    self.begin(Work::NewView { view }, None, turn);
                }
            }
            Event::SaveAsShared { name } if self.allows(Command::SaveAsShared, can) => {
                if let Some(view) = self.copied(&name, turn) {
                    let view = ViewRecord {
                        parent: None,
                        ..view
                    };
                    self.begin(Work::NewShared { view }, None, turn);
                }
            }
            Event::MakeDefault {} if self.allows(Command::MakeDefault, can) => {
                let view = self.open.id();
                self.begin(Work::MakeDefault { view }, None, turn);
            }
            Event::Publish { name } => self.publish(&name, false, turn),
            Event::PublishAnyway { name } => self.publish(&name, true, turn),
            Event::ResetView {} if self.allows(Command::ResetView, can) => match self.open {
                Key::Shared(_) => {
                    self.begin(Work::RemoveOwn { published: None }, Some(self.open), turn);
                }
                Key::Own(_) => self.change(Event::ResetView {}, turn),
            },
            Event::DeleteView {} if self.allows(Command::DeleteView, can) => {
                self.asked = Some(self.open);
                turn.effect(Effect::Ask {
                    question: Question::DeleteView,
                });
            }
            Event::Confirmed {
                question: Question::DeleteView,
            } if self.asked.take() == Some(self.open) => {
                let work = match self.open {
                    Key::Shared(Some(id)) => Work::RemoveShared { id },
                    _ => Work::RemoveOwn { published: None },
                };
                self.begin(work, Some(self.open), turn);
            }
            Event::SaveAsShared { .. }
            | Event::MakeDefault {}
            | Event::ResetView {}
            | Event::DeleteView {}
            | Event::Confirmed { .. } => {}
            change => self.change(change, turn),
        }
    }

    /// Makes a waiting save due without its timer. Returns whether one was waiting.
    fn stop_waiting(&mut self) -> bool {
        let mut stopped = false;
        for slot in &mut self.slots {
            if matches!(slot.step, Step::Waiting) {
                slot.step = Step::Idle;
                stopped = true;
            }
        }
        stopped
    }

    /// Makes a waiting save due at once, and stops the page's timer for it.
    fn settle(&mut self, turn: &mut Turn<'_>) {
        if self.stop_waiting() {
            turn.effect(Effect::StopSaveTimer);
        }
    }

    /// Opens a view. One the person did not choose is not remembered, so that the list's default
    /// keeps opening for them when it changes.
    fn open_view(&mut self, key: Key, chosen: bool, turn: &mut Turn<'_>) {
        self.settle(turn);
        self.open = key;
        self.asked = None;
        turn.opened = true;
        turn.effect(Effect::Remember {
            view: key.id().filter(|_| chosen),
        });
    }

    /// The open view's settings as an ordinary view called `name`, linked to the shared view they
    /// come from. Says so and returns `None` when no view can have that name.
    fn copied(&self, name: &str, turn: &mut Turn<'_>) -> Option<ViewRecord> {
        let name = usable_name(name, turn)?;
        let (view, _) = self.shown(&turn.config.resolved)?;
        let parent = match self.open {
            Key::Shared(id) => id,
            Key::Own(_) => view.parent,
        };
        Some(ViewRecord {
            name,
            parent: parent.filter(|id| self.shared_view(*id).is_some()),
            auto: false,
            base: None,
            ..view
        })
    }

    fn begin(&mut self, work: Work, holds: Option<Key>, turn: &mut Turn<'_>) {
        if self.action.is_some() {
            turn.say(BUSY);
            return;
        }
        if holds.is_some() {
            self.settle(turn);
        }
        self.action = Some(Action::new(work, holds));
    }

    /// Starts writing the open copy over its shared view. If that changed since the copy was made,
    /// or the copy doesn't say what it was made from, the person is asked first.
    fn publish(&mut self, name: &str, anyway: bool, turn: &mut Turn<'_>) {
        let resolved = &turn.config.resolved;
        if !self.allows(Command::Publish, turn.config.can) {
            return;
        }
        let (Some(id), Some((view, _)), Some(base)) = (
            self.open.id(),
            self.shown(resolved),
            self.fingerprint(self.open.id(), resolved),
        ) else {
            return;
        };
        let Some(name) = usable_name(name, turn) else {
            return;
        };
        if !anyway && view.base.as_ref() != Some(&base) {
            turn.effect(Effect::Ask {
                question: Question::PublishOver,
            });
            return;
        }
        let sent = ViewRecord {
            id,
            name,
            parent: None,
            auto: false,
            base: None,
            ..view
        };
        self.begin(Work::Publish { sent, base }, Some(self.open), turn);
    }

    /// Applies a change to the open view and starts the save timer. On a shared view the first
    /// change makes the person's copy.
    fn change(&mut self, event: Event, turn: &mut Turn<'_>) {
        let resolved = &turn.config.resolved;
        let removing = self.action.as_ref().is_some_and(|action| {
            action.holds == Some(self.open)
                && matches!(action.work, Work::RemoveOwn { published: None })
        });
        let Some((before, dropped)) = self.shown(resolved) else {
            return;
        };
        let mut view = before.clone();
        if let Err(reason) = self.edit(&mut view, event, resolved) {
            turn.say(reason);
            return;
        }
        if view == before {
            return;
        }
        if removing {
            turn.say(BUSY);
            return;
        }
        // The server makes the same check, so a setting that fails it would stop every later save.
        if check_view(&view, resolved).is_err() {
            turn.say(UNUSABLE);
            return;
        }
        if self.slot(self.open).is_none() {
            view.auto = true;
            view.parent = self.open.id();
            view.base = self.fingerprint(view.parent, resolved);
            self.slots
                .insert(0, Slot::unstored(self.open, before, dropped));
        }
        let held = self.holds(self.open);
        let Some(slot) = self.slot_mut(self.open) else {
            return;
        };
        slot.view = view;
        if !held && matches!(slot.step, Step::Idle | Step::Waiting) {
            slot.step = Step::Waiting;
            turn.effect(Effect::StartSaveTimer { ms: SAVE_DELAY_MS });
        }
    }

    /// Makes the change `event` asks for in `view`, the open view's settings.
    ///
    /// # Errors
    /// Returns the sentence to show when the change is refused.
    fn edit(
        &self,
        view: &mut ViewRecord,
        event: Event,
        resolved: &ResolvedType,
    ) -> Result<(), String> {
        match event {
            Event::SetFilter { column, condition } => {
                let at = view
                    .filters
                    .iter()
                    .position(|filter| filter.column == column);
                match (condition, at.and_then(|at| view.filters.get_mut(at))) {
                    (Some(condition), Some(filter)) => filter.condition = condition,
                    (Some(condition), None) => view.filters.push(Filter { column, condition }),
                    (None, _) => view.filters.retain(|filter| filter.column != column),
                }
            }
            Event::ClearAll {} => {
                view.filters.clear();
                view.sort.clear();
            }
            Event::CycleSort { column } => {
                let full = view.sort.len() >= MAX_SORT_KEYS;
                match view.sort.iter_mut().find(|key| key.column == column) {
                    Some(key) if key.descending => key.descending = false,
                    Some(_) => view.sort.retain(|key| key.column != column),
                    None if full => {
                        return Err(format!(
                            "A view can sort by at most {MAX_SORT_KEYS} columns."
                        ));
                    }
                    None => view.sort.push(SortKey {
                        column,
                        descending: true,
                    }),
                }
            }
            Event::SetWidth { column, px } => {
                let px = px
                    .round()
                    .clamp(f64::from(MIN_COLUMN_WIDTH), f64::from(MAX_COLUMN_WIDTH));
                if let Some(shown) = view.columns.iter_mut().find(|shown| shown.column == column) {
                    shown.width = Some(px as u16);
                }
            }
            Event::SetMode { mode } => {
                if mode == ViewMode::Kanban && view.kanban.is_none() {
                    let column = chips_default(resolved)
                        .and_then(|chips| chips.colour)
                        .ok_or("This list has no choice field to make lanes from.")?;
                    view.kanban = Some(Kanban {
                        column,
                        order: Vec::new(),
                    });
                }
                view.mode = mode;
            }
            Event::SetPageSize { size } => view.page_size = size,
            Event::TogglePin { row } => {
                if view.pinned.contains(&row) {
                    view.pinned.retain(|pinned| *pinned != row);
                } else if view.pinned.len() >= MAX_PINNED_ITEMS {
                    return Err(format!("A view can pin at most {MAX_PINNED_ITEMS} items."));
                } else {
                    view.pinned.push(row);
                }
            }
            Event::EditView {
                name,
                columns,
                chips,
                kanban,
            } => {
                if let (Key::Own(_), Some(name)) = (self.open, name) {
                    view.name = clean_name(&name).ok_or(BAD_NAME)?;
                }
                view.columns = arranged(&view.columns, &columns, resolved);
                view.chips = chips.or(view.chips.take());
                view.kanban = kanban.or(view.kanban.take());
            }
            Event::KeepMine {} if self.note(resolved).is_some() => {
                view.base = self.fingerprint(self.open.id(), resolved);
            }
            Event::ResetView {} => {
                if let Some((original, _)) = view
                    .parent
                    .and_then(|parent| self.original(Some(parent), resolved))
                {
                    *view = ViewRecord {
                        id: view.id,
                        name: std::mem::take(&mut view.name),
                        parent: view.parent,
                        ..original
                    };
                }
            }
            _ => {}
        }
        Ok(())
    }

    // Saves.

    fn holds(&self, key: Key) -> bool {
        self.action
            .as_ref()
            .is_some_and(|action| action.holds == Some(key))
    }

    /// Sends every save that is due.
    fn send_saves(&mut self, turn: &mut Turn<'_>) {
        let held = self.action.as_ref().and_then(|action| action.holds);
        for slot in &mut self.slots {
            if held != Some(slot.key) && matches!(slot.step, Step::Idle) && slot.unsaved() {
                slot.save(turn);
            }
        }
    }

    /// Handles the answer to a request of one view. Until it is understood, the view has failed.
    fn slot_answered(&mut self, number: u32, status: u16, body: Value, turn: &mut Turn<'_>) {
        let waiting = self.slots.iter_mut().enumerate().find(|(_, slot)| {
            matches!(slot.step,
                Step::Out { number: out, .. } | Step::Finding { number: out, .. } if out == number)
        });
        let Some((at, slot)) = waiting else {
            return;
        };
        match std::mem::replace(&mut slot.step, Step::Failed) {
            Step::Out { sent, .. } => self.save_answered(at, *sent, status, body, turn),
            Step::Finding { refused, .. } => self.found(at, refused, status, body, turn),
            Step::Idle | Step::Waiting | Step::Failed => {}
        }
    }

    fn save_answered(
        &mut self,
        at: usize,
        sent: ViewRecord,
        status: u16,
        mut body: Value,
        turn: &mut Turn<'_>,
    ) {
        let Some(slot) = self.slots.get_mut(at) else {
            return;
        };
        // Each way on sets the view idle again, so that what still differs is sent at once. The
        // others leave it failed.
        let error = error_code(&body);
        let version = take::<i32>(&mut body, "version");
        let answer = take::<ViewRecord>(&mut body, "view");
        match (status, error.as_str(), version, answer) {
            (200..=299, _, Some(version), Some(answer)) => {
                // The server decides what the view is called and linked to. The settings are the
                // ones sent.
                if slot.view.name == sent.name {
                    slot.view.name.clone_from(&answer.name);
                }
                if slot.view.base == sent.base {
                    slot.view.base.clone_from(&answer.base);
                }
                // A copy whose shared view is gone was stored just before that. The server has
                // made it an ordinary view since.
                let auto = answer.auto && matches!(slot.key, Key::Shared(_));
                let stored = ViewRecord {
                    id: answer.id,
                    name: answer.name,
                    parent: answer.parent.filter(|_| auto || !answer.auto),
                    auto,
                    base: answer.base.filter(|_| auto),
                    ..sent
                };
                let own = (!auto).then_some(Key::Own(stored.id));
                slot.take_stored(version, stored);
                slot.dropped = 0;
                match (slot.key, own) {
                    // A copy is stored as an ordinary view when its shared view is gone.
                    (Key::Shared(Some(parent)), Some(_)) => self.lose_shared(parent, turn),
                    (key, Some(own)) => self.rekey(key, own, turn),
                    (_, None) => {}
                }
            }
            // Another tab saved this view first: the last change wins.
            (409, "view_changed", Some(version), _) => {
                slot.stored = Some(Stored {
                    version,
                    view: None,
                });
                slot.step = Step::Idle;
            }
            // Another tab made the copy first: it becomes this one.
            (409, "copy_exists", Some(version), Some(theirs)) => {
                slot.view.id = theirs.id;
                slot.view.name = theirs.name;
                slot.stored = Some(Stored {
                    version,
                    view: None,
                });
                slot.unanswered = false;
                slot.step = Step::Idle;
            }
            (409, "name_taken", ..) => {
                // A refused new name goes back, so that the other changes can be saved. Without
                // another name to go back to, the server is asked how it holds the view.
                let stored_name = slot
                    .stored
                    .as_ref()
                    .and_then(|stored| stored.view.as_ref())
                    .map(|view| &view.name);
                if let Some(name) = stored_name.filter(|name| **name != sent.name) {
                    if slot.view.name == sent.name {
                        slot.view.name.clone_from(name);
                    }
                    slot.step = Step::Idle;
                    turn.say(NAME_TAKEN);
                } else {
                    slot.find(Some(sent.name), turn);
                }
            }
            // Deleted in another tab: the next save makes it again.
            (404, ..) if slot.stored.is_some() => {
                let stored = slot.stored.take().and_then(|stored| stored.view);
                slot.last_name = stored.map(|view| view.name);
                slot.step = Step::Idle;
            }
            // Sending these again can't help, so the person is told why.
            (413 | 422, ..) => turn.say(refusal(status, &error, &body, &turn.config.resolved)),
            _ => {
                if slot.stored.is_none() && unknown_outcome(status) {
                    slot.unanswered = true;
                    slot.last_name = Some(sent.name);
                }
            }
        }
    }

    /// Goes on with a view that was looked for among the person's stored views: as the one found,
    /// or else as one still to be created. Stays failed when the views could not be read.
    fn found(
        &mut self,
        at: usize,
        refused: Option<String>,
        status: u16,
        mut body: Value,
        turn: &mut Turn<'_>,
    ) {
        let Some(own) = own_views(&mut body).filter(|_| succeeded(status)) else {
            return;
        };
        let others: Vec<Uuid> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != at)
            .map(|(_, slot)| slot.view.id)
            .collect();
        let Some(slot) = self.slots.get_mut(at) else {
            return;
        };
        let found = own
            .iter()
            .find(|(view, _)| !others.contains(&view.id) && slot.is_held_as(view));
        let refused = refused.filter(|name| *name == slot.view.name);
        if let Some((view, version)) = found {
            let was_stored = slot.stored.is_some();
            slot.take_stored(*version, view.clone());
            let (key, own) = (slot.key, Key::Own(view.id));
            if let Some(refused) = refused {
                if view.name != refused {
                    slot.view.name.clone_from(&view.name);
                    turn.say(NAME_TAKEN);
                } else if was_stored {
                    // The server refused the very name it holds. Sending it at once can't help.
                    slot.step = Step::Failed;
                }
            }
            if matches!(key, Key::Own(_)) {
                self.rekey(key, own, turn);
            }
            return;
        }
        slot.stored = None;
        slot.unanswered = false;
        slot.last_name = None;
        let Some(refused) = refused else {
            slot.step = Step::Idle;
            return;
        };
        // Another view has the name. If none is seen to have it, Retry sends it again.
        let taken: Vec<&str> = own.iter().map(|(view, _)| view.name.as_str()).collect();
        if taken.contains(&refused.as_str()) {
            slot.view.name = free_name(&refused, &taken);
            slot.step = Step::Idle;
            turn.say(format!(
                "You already have a view called “{refused}”, so this one is now called “{}”.",
                slot.view.name
            ));
        }
    }

    /// Moves everything that belongs to the view `from` to `to`.
    fn rekey(&mut self, from: Key, to: Key, turn: &mut Turn<'_>) {
        if from == to {
            return;
        }
        if let Some(slot) = self.slot_mut(from) {
            slot.key = to;
        }
        if let Some(action) = self
            .action
            .as_mut()
            .filter(|action| action.holds == Some(from))
        {
            action.holds = Some(to);
        }
        if self.open == from {
            self.open = to;
            turn.effect(Effect::Remember { view: to.id() });
        }
    }

    /// Forgets a shared view that no longer exists. The person's copy of it becomes a view of
    /// their own, as it does on the server. One not stored yet keeps its link, which tells the
    /// server to store it under a free name.
    fn lose_shared(&mut self, id: Uuid, turn: &mut Turn<'_>) {
        self.shared.retain(|view| view.id != id);
        self.default_view = self.default_view.filter(|default| *default != id);
        let copy = Key::Shared(Some(id));
        let mut own = None;
        for slot in &mut self.slots {
            if slot.key == copy {
                own = Some(Key::Own(slot.view.id));
                if slot.stored.is_none() {
                    continue;
                }
            }
            let stored = slot.stored.as_mut().and_then(|stored| stored.view.as_mut());
            for view in std::iter::once(&mut slot.view).chain(stored) {
                if view.parent == Some(id) {
                    view.parent = None;
                    view.auto = false;
                    view.base = None;
                }
            }
        }
        if let Some(own) = own {
            self.rekey(copy, own, turn);
        }
    }

    /// Takes the shared views of an answer that says they changed.
    fn adopt_shared(&mut self, body: &mut Value, turn: &mut Turn<'_>) {
        let before: Vec<Uuid> = self.shared.iter().map(|view| view.id).collect();
        if !self.read_shared(body) {
            return;
        }
        for id in before {
            if self.shared_view(id).is_none() {
                self.lose_shared(id, turn);
            }
        }
    }

    // Commands of the view menu.

    /// Before the view `key` is removed, finds out which one the server holds after a create whose
    /// outcome is unknown. Gives the removal up when that was tried and failed.
    fn look_first(&mut self, key: Key, turn: &mut Turn<'_>) {
        let Some(action) = &mut self.action else {
            return;
        };
        if action.looked {
            let published = matches!(action.work, Work::RemoveOwn { published: Some(_) });
            self.action = None;
            turn.say(if published {
                PUBLISHED_COPY_LEFT
            } else {
                NOT_REMOVED
            });
            return;
        }
        action.looked = true;
        if let Some(slot) = self.slot_mut(key) {
            slot.save(turn);
        }
    }

    /// Sends the action's request once it can go: a removal waits for the answer to a save that is
    /// out, and a new view for an identifier.
    fn advance_action(&mut self, turn: &mut Turn<'_>) {
        let Some(action) = self
            .action
            .as_mut()
            .filter(|action| action.number.is_none())
        else {
            return;
        };
        if let Work::NewView { view } | Work::NewShared { view } = &mut action.work {
            let Some(id) = turn.new_id.take() else {
                return;
            };
            view.id = id;
        }
        let Some(action) = &self.action else {
            return;
        };
        let slot = action.holds.and_then(|key| self.slot(key));
        let saving = slot.is_some_and(Slot::is_out);
        let views_version = self.views_version;
        let request = match &action.work {
            Work::Publish { sent, base } => Request::SaveSharedView {
                id: sent.id,
                view: sent.clone(),
                views_version,
                base: Some(base.clone()),
            },
            Work::RemoveOwn { .. } | Work::RemoveShared { .. } if saving => return,
            Work::RemoveOwn { .. } if slot.is_some_and(|slot| slot.unanswered) => {
                if let Some(key) = action.holds {
                    self.look_first(key, turn);
                }
                return;
            }
            Work::RemoveOwn { published } => match slot.filter(|slot| slot.stored.is_some()) {
                Some(slot) => Request::DeleteOwnView { id: slot.view.id },
                None => {
                    // It was never stored, or another tab deleted it.
                    let (key, published) = (action.holds, published.clone());
                    self.action = None;
                    self.removed(key, published, turn);
                    return;
                }
            },
            Work::RemoveShared { id } => Request::DeleteSharedView {
                id: *id,
                views_version,
            },
            Work::MakeDefault { view } => Request::SetDefaultView {
                view: *view,
                views_version,
            },
            Work::NewView { view } => Request::SaveOwnView {
                id: view.id,
                view: view.clone(),
                version: None,
            },
            Work::NewShared { view } => Request::SaveSharedView {
                id: view.id,
                view: view.clone(),
                views_version,
                base: None,
            },
        };
        let number = turn.send(request);
        if let Some(action) = &mut self.action {
            action.number = Some(number);
        }
    }

    fn action_answered(&mut self, status: u16, mut body: Value, turn: &mut Turn<'_>) {
        let Some(Action { work, holds, .. }) = self.action.take() else {
            return;
        };
        let error = error_code(&body);
        if succeeded(status) {
            let view = take::<ViewRecord>(&mut body, "view");
            let views_version = take::<u32>(&mut body, "views_version");
            match (work, view, views_version) {
                (Work::Publish { sent, .. }, Some(view), Some(version)) => {
                    self.share(view, version);
                    self.published(holds, sent.fingerprint(), turn);
                    return;
                }
                (Work::RemoveOwn { published }, ..) => {
                    self.removed(holds, published, turn);
                    return;
                }
                (Work::RemoveShared { id }, ..) => {
                    // The answer is empty. The server raises the version by one for the delete.
                    self.views_version = self.views_version.saturating_add(1);
                    self.lose_shared(id, turn);
                    turn.say("The view was deleted.");
                    return;
                }
                (Work::NewView { .. }, Some(view), _) => {
                    if let Some(version) = take(&mut body, "version") {
                        let key = Key::Own(view.id);
                        let slot = Slot::loaded(key, &view, version, &turn.config.resolved);
                        self.slots.insert(0, slot);
                        self.open_view(key, true, turn);
                        return;
                    }
                }
                (Work::NewShared { .. }, Some(view), Some(version)) => {
                    let key = Key::Shared(Some(view.id));
                    self.share(view, version);
                    self.open_view(key, true, turn);
                    turn.say("The view is now shared with everyone.");
                    return;
                }
                (Work::MakeDefault { view }, _, Some(version)) => {
                    self.default_view = view;
                    self.views_version = version;
                    turn.say("This view now opens first for everyone.");
                    return;
                }
                _ => {}
            }
            // A success that can't be read: nothing here can be relied on.
            turn.say(refusal(status, &error, &body, &turn.config.resolved));
            return;
        }
        match (work, error.as_str()) {
            (Work::NewView { view }, _) if unknown_outcome(status) => {
                // It may be stored. As a view that failed to save, it is found again by Retry.
                let key = Key::Own(view.id);
                let mut slot = Slot::unstored(key, view, 0);
                slot.unanswered = true;
                slot.last_name = Some(slot.view.name.clone());
                slot.step = Step::Failed;
                self.slots.insert(0, slot);
                self.open_view(key, true, turn);
                turn.say(refusal(status, &error, &body, &turn.config.resolved));
            }
            (Work::Publish { sent, .. }, "shared_view_changed") => {
                self.adopt_shared(&mut body, turn);
                if self.shared_view(sent.id).is_some() {
                    turn.effect(Effect::Ask {
                        question: Question::PublishOver,
                    });
                } else {
                    turn.say(ORIGINAL_GONE);
                }
            }
            (Work::RemoveOwn { published: Some(_) }, _) => turn.say(PUBLISHED_COPY_LEFT),
            (Work::RemoveShared { id }, _) if status == 404 => {
                self.lose_shared(id, turn);
                turn.say("The view was deleted.");
            }
            (_, code) => {
                if code == "views_changed" {
                    self.adopt_shared(&mut body, turn);
                }
                turn.say(refusal(status, &error, &body, &turn.config.resolved));
            }
        }
    }

    /// Adds or replaces a shared view that was just stored.
    fn share(&mut self, view: ViewRecord, views_version: u32) {
        self.views_version = views_version;
        match self.shared.iter_mut().find(|shared| shared.id == view.id) {
            Some(shared) => *shared = view,
            None => self.shared.push(view),
        }
    }

    /// After the copy was written to its shared view: deletes the copy, unless the person has
    /// changed it since. Either way it now rests on what was published.
    fn published(&mut self, key: Option<Key>, fingerprint: String, turn: &mut Turn<'_>) {
        if let Some(slot) = key.and_then(|key| self.slot_mut(key)) {
            slot.view.base = Some(fingerprint.clone());
            if slot.view.fingerprint() == fingerprint {
                let published = Some(fingerprint);
                self.action = Some(Action::new(Work::RemoveOwn { published }, key));
                return;
            }
        }
        turn.say(PUBLISHED);
    }

    /// After the view `key` was deleted on the server, or turned out not to be there. A copy
    /// changed since it was published holds something new, so it stays and is created again.
    fn removed(&mut self, key: Option<Key>, published: Option<String>, turn: &mut Turn<'_>) {
        let Some(key) = key else {
            return;
        };
        match self.slot_mut(key) {
            Some(slot)
                if published
                    .as_ref()
                    .is_some_and(|published| slot.view.fingerprint() != *published) =>
            {
                slot.stored = None;
                slot.last_name = None;
                slot.step = Step::Idle;
            }
            _ => self.slots.retain(|slot| slot.key != key),
        }
        turn.say(match (published, key) {
            (Some(_), _) => PUBLISHED,
            (None, Key::Shared(_)) => "Your changes to this view were removed.",
            (None, Key::Own(_)) => "The view was deleted.",
        });
    }

    // The screen.

    pub(crate) fn screen(&self, config: &Config) -> ViewsScreen {
        let resolved = &config.resolved;
        let state = match self.load {
            Load::Start | Load::Asked(_) => LoadState::Loading,
            Load::Failed => LoadState::Failed,
            Load::Ready => LoadState::Ready,
        };
        let shown = self.shown(resolved).filter(|_| state == LoadState::Ready);
        let Some((current, dropped)) = shown else {
            return ViewsScreen {
                state,
                current: default_view(resolved),
                title: String::new(),
                changed: false,
                menu: Menu::default(),
                note: None,
                dropped: 0,
                save: SaveState::Saved,
                cannot_finish: false,
                commands: Vec::new(),
            };
        };
        let menu = self.menu(&default_view(resolved));
        // A copy goes by its shared view's name, whatever name it is stored under.
        let title = menu
            .shared
            .iter()
            .find(|entry| entry.open)
            .map_or_else(|| current.name.clone(), |entry| entry.name.clone());
        let (save, cannot_finish) = self.save_state();
        ViewsScreen {
            state,
            current,
            title,
            changed: matches!(self.open, Key::Shared(_)) && self.slot(self.open).is_some(),
            menu,
            note: self.note(resolved),
            dropped,
            save,
            cannot_finish,
            commands: Command::ALL
                .into_iter()
                .filter(|command| self.allows(*command, config.can))
                .collect(),
        }
    }

    fn menu(&self, all_items: &ViewRecord) -> Menu {
        let entry = |key: Key, name: &str| MenuView {
            id: key.id(),
            name: name.to_owned(),
            changed: matches!(key, Key::Shared(_)) && self.slot(key).is_some(),
            default: key == Key::Shared(self.default_view),
            open: key == self.open,
        };
        Menu {
            shared: std::iter::once(entry(Key::Shared(None), &all_items.name))
                .chain(
                    self.shared
                        .iter()
                        .map(|view| entry(Key::Shared(Some(view.id)), &view.name)),
                )
                .collect(),
            own: self
                .slots
                .iter()
                .filter(|slot| matches!(slot.key, Key::Own(_)))
                .map(|slot| entry(slot.key, &slot.view.name))
                .collect(),
        }
    }

    /// The state of the saves of all views, since leaving the page would lose any of them, and
    /// whether leaving now would lose one.
    fn save_state(&self) -> (SaveState, bool) {
        let failed = self
            .slots
            .iter()
            .any(|slot| matches!(slot.step, Step::Failed));
        let saving = self.action.is_some() || self.slots.iter().any(Slot::is_out);
        let waiting: Vec<usize> = self
            .slots
            .iter()
            .filter(|slot| matches!(slot.step, Step::Idle | Step::Waiting) && slot.unsaved())
            .map(Slot::body_bytes)
            .collect();
        let state = if failed {
            SaveState::Failed
        } else if saving {
            SaveState::Saving
        } else if waiting.is_empty() {
            SaveState::Saved
        } else {
            SaveState::Waiting
        };
        let too_large = waiting.iter().sum::<usize>() > MAX_LEAVING_BYTES;
        (state, failed || saving || too_large)
    }
}

fn succeeded(status: u16) -> bool {
    (200..300).contains(&status)
}

/// Whether the server may have done what an unusable answer of this `status` is about. It did not
/// when it refused.
fn unknown_outcome(status: u16) -> bool {
    !(400..500).contains(&status)
}

/// Takes the person's own views and their versions out of an answer, or `None` when they are not
/// all there.
fn own_views(body: &mut Value) -> Option<Vec<(ViewRecord, i32)>> {
    take::<Vec<Value>>(body, "personal")?
        .into_iter()
        .map(|mut own| Some((take(&mut own, "view")?, take(&mut own, "version")?)))
        .collect()
}

/// Takes `name` out of an answer, or `None` when it is absent or of another type. A `null` is
/// absent unless `T` has a place for it.
fn take<T: DeserializeOwned>(body: &mut Value, name: &str) -> Option<T> {
    from_json(body.get_mut(name)?.take()).ok()
}

/// The code the server gives for a refusal, or an empty text.
fn error_code(body: &Value) -> String {
    body.get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// `name` without surrounding spaces, if a view can have it.
fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    valid_name(name).then(|| name.to_owned())
}

/// As [`clean_name`], and says why when the name can't be used.
fn usable_name(name: &str, turn: &mut Turn<'_>) -> Option<String> {
    let name = clean_name(name);
    if name.is_none() {
        turn.say(BAD_NAME);
    }
    name
}

/// The first of `name (2)`, `name (3)` … that is not `taken`. `name` is shortened when the result
/// would be too long.
fn free_name(name: &str, taken: &[&str]) -> String {
    (2_u32..)
        .map(|number| {
            let suffix = format!(" ({number})");
            let room = MAX_NAME_CHARS.saturating_sub(suffix.len());
            let stem: String = name.chars().take(room).collect();
            format!("{}{suffix}", stem.trim_end())
        })
        .find(|candidate| !taken.contains(&candidate.as_str()))
        .unwrap_or_default()
}

/// The columns `listed` by the view editor, in that order, with the widths they had. The editor
/// lists only the item's own visible fields, so the others in `before` keep their place.
fn arranged(before: &[ViewColumn], listed: &[Uuid], resolved: &ResolvedType) -> Vec<ViewColumn> {
    let is_listed = |column: Uuid| {
        resolved
            .root
            .fields
            .iter()
            .any(|field| field.column.id == column && !field.uses.hidden)
    };
    let mut columns: Vec<ViewColumn> = listed
        .iter()
        .filter(|column| is_listed(**column))
        .map(|column| ViewColumn {
            column: *column,
            width: before
                .iter()
                .find(|shown| shown.column == *column)
                .and_then(|shown| shown.width),
        })
        .collect();
    for (at, kept) in before.iter().enumerate() {
        if !is_listed(kept.column) {
            columns.insert(at.min(columns.len()), kept.clone());
        }
    }
    columns
}

/// The sentence for a request the server refused or never answered.
fn refusal(status: u16, error: &str, body: &Value, resolved: &ResolvedType) -> String {
    let text = match (status, error) {
        (0, _) => "The server could not be reached. Try again.",
        (401, _) => "You were signed out. Sign in and try again.",
        (403, _) => "You don’t have permission to do that.",
        (404, _) => "That could not be found. Reload the page and try again.",
        (413, _) => "This view has too many settings to save. Remove some and try again.",
        (_, "name_taken") => NAME_TAKEN,
        (_, "views_changed") => "Someone else changed the shared views. Check them and try again.",
        (_, "invalid_view") => {
            let field = body
                .get("column")
                .and_then(Value::as_str)
                .and_then(|column| column.parse().ok())
                .and_then(|column| resolved.field(column));
            if let Some((field, _)) = field {
                return format!(
                    "The view’s setting for {} can’t be used. Change or remove it and try again.",
                    field.column.name
                );
            }
            "The view’s name or one of its settings can’t be used, or the list already has 50 views."
        }
        _ => "The server could not do that. Try again.",
    };
    text.to_owned()
}
