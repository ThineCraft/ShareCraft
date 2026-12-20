//! Saving the item in the panel.

use serde_json::Value;
use table_core::{FormModel, GROUP_FULL, Place, SINGLE_ENTRY, ViewRecord};
use uuid::Uuid;

use super::{Answer, Next, Panel, PanelSession, not_stored};
use crate::answers::{blamed_column, error_code, invalid_value, refusal};
use crate::protocol::{Config, Effect, FocusTarget, Request};
use crate::rows::{ITEM_GONE, Item, RowSession};
use crate::table::Session;
use crate::views::Turn;

pub(super) const NO_ANSWER: &str = "The server didn’t answer. The item may have been saved: check the list \
                         before you save again.";
const TYPED_SINCE: &str =
    "The item was saved, but not what you typed after that. Save again to keep it.";
const TYPED_SINCE_READ_ONLY: &str = "The item was saved, but not what you typed after that. You \
                                     don’t have permission to change it now.";
const CHANGED: &str = "The columns of this list changed. Check the fields and save again.";
const NOTHING_SAVED: &str = "Nothing was saved, because this list’s fields have changed. Copy what \
                             you typed, then reload the page.";

/// How far saving the item is.
#[derive(Debug)]
pub(super) enum Save {
    None,
    /// It waits for a save or the deletion of the same item in the rows.
    Waiting,
    /// The request of this number is out, with this form.
    Out {
        number: u32,
        sent: Box<FormModel>,
    },
}

impl Save {
    /// Ends the save that request `number` is for, and returns what was sent.
    pub(super) fn answered(&mut self, number: u32) -> Option<Box<FormModel>> {
        match std::mem::replace(self, Self::None) {
            Self::Out { number: out, sent } if out == number => Some(sent),
            other => {
                *self = other;
                None
            }
        }
    }
}

impl Panel {
    /// Gives up a save, and with it what was to come after it.
    pub(super) fn stop_saving(&mut self) {
        self.save = Save::None;
        self.next = None;
    }

    /// Checks the form, and sends it if nothing is wrong.
    fn send(&mut self, turn: &mut Turn<'_>) {
        self.stop_if_blocked();
        let (Save::Waiting, Some(form)) = (&self.save, &mut self.form) else {
            return;
        };
        if let Some(place) = form.check() {
            // A group with too many entries has no field to show that beside.
            if let Some(group) = turn.config.resolved.group(place.column) {
                let sentence = if group.repeating {
                    GROUP_FULL
                } else {
                    SINGLE_ENTRY
                };
                self.message = Some(sentence.to_owned());
            } else {
                turn.effect(Effect::Focus {
                    target: FocusTarget::Field(place),
                });
            }
            self.stop_saving();
            return;
        }
        let mut body = form.to_input();
        if let (Some(version), Some(body)) = (&form.version, body.as_object_mut()) {
            body.insert("version".to_owned(), Value::String(version.clone()));
        }
        // The version of the type this form was made from: the server refuses a value for a field
        // the type has lost since.
        if let Some(body) = body.as_object_mut() {
            body.insert(
                "type_version".to_owned(),
                turn.config.resolved.version.into(),
            );
        }
        let request = Request::SaveRow { id: form.id, body };
        self.save = Save::Out {
            number: turn.out.send(Session::Panel, request, false),
            sent: Box::new(form.clone()),
        };
    }

    /// A save that waits doesn't go out once the item is known not to fit this page any more.
    fn stop_if_blocked(&mut self) {
        if self.blocked.is_some() && matches!(self.save, Save::Waiting) {
            self.stop_saving();
        }
    }

    /// Goes on as `item`, which the server `stored` from the form `sent`. What was typed since
    /// stays. Returns whether the form must be drawn again.
    fn become_saved(
        &mut self,
        mut sent: FormModel,
        item: &Item,
        stored: &Value,
        config: &Config,
    ) -> bool {
        let ids = sent.stored_ids(stored);
        sent.go_on_from(stored, &ids);
        self.clean = sent.to_input();
        self.row = Some(item.id);
        self.title = item.title(&config.resolved);
        self.unanswered.clear();
        self.form.as_mut().is_some_and(|form| {
            form.version = Some(item.version.clone());
            form.go_on_from(stored, &ids)
        })
    }
}

/// The place of the value in `column` that the server refused in `sent`, which then shows why in
/// `form`. `None` when it could be one of several, or was changed since.
fn find_refused(
    form: &mut FormModel,
    sent: &mut FormModel,
    column: Uuid,
    reason: String,
) -> Option<Place> {
    let places = sent.places(column);
    let [only] = places.as_slice() else {
        return None;
    };
    let refused = sent.field_mut(only)?;
    let field = form
        .field_mut(only)
        .filter(|field| field.value == refused.value)?;
    field.error = Some(reason);
    Some(only.clone())
}

impl PanelSession {
    /// The item whose save is out.
    pub(crate) fn saving_row(&self) -> Option<Uuid> {
        let panel = self.open.as_ref()?;
        panel.row.filter(|_| matches!(panel.save, Save::Out { .. }))
    }

    /// The person pressed Save. That counts once until the answer is here. After a conflict the
    /// server would refuse it again.
    pub(super) fn save(&mut self, config: &Config) {
        let open = self.open.as_mut().filter(|panel| !panel.is_saving());
        let Some(panel) = open.filter(|panel| panel.form.is_some() && !panel.is_read_only(config))
        else {
            return;
        };
        panel.message = None;
        if panel.conflict.is_none() {
            panel.load = None;
            panel.save = Save::Waiting;
            self.asked = None;
        }
    }

    /// Sends the save that waits, unless the rows are changing the same item.
    pub(crate) fn settle(&mut self, rows: &RowSession, turn: &mut Turn<'_>) {
        if let Some(panel) = &mut self.open
            && !panel.row.is_some_and(|row| rows.is_busy(row))
        {
            panel.send(turn);
        }
    }

    /// Takes the answer to the save of the form `sent`.
    pub(super) fn save_answered(
        &mut self,
        mut sent: FormModel,
        answer: Answer,
        rows: &mut RowSession,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let Answer {
            number,
            status,
            mut body,
        } = answer;
        let resolved = &turn.config.resolved;
        let Some(panel) = &mut self.open else {
            return;
        };
        let error = error_code(&body);
        match (status, error.as_str(), Item::read(&mut body)) {
            (200..=299, _, Some(item)) => {
                self.saved(sent, item, number, rows, view, turn);
                return;
            }
            (409, "item_changed", Some(item)) => {
                let stored = item.json();
                let is_stored = |form: &FormModel| not_stored(form, &stored).is_empty();
                // After a save without an answer, the item may have changed by that one.
                if !panel.unanswered.is_empty() && is_stored(&sent) {
                    self.saved(sent, item, number, rows, view, turn);
                    return;
                }
                let ours = panel.unanswered.iter().position(is_stored);
                if let Some(ours) = ours.map(|at| panel.unanswered.swap_remove(at)) {
                    let redraw = panel.become_saved(ours, &item, &stored, turn.config);
                    panel.save = Save::Waiting;
                    if redraw {
                        self.redraw();
                    }
                    rows.take_save(sent.version.as_deref().unwrap_or(""), item, number, turn);
                    return;
                }
                let who = item.saved_by();
                if panel.is_dirty() {
                    panel.conflict = Some(format!(
                        "{who} saved this item meanwhile. Reload takes their version and drops \
                         what you typed."
                    ));
                } else {
                    let message =
                        format!("{who} saved this item meanwhile. Their version is shown.");
                    self.show(&item, turn.config);
                    if let Some(panel) = &mut self.open {
                        panel.message = Some(message);
                    }
                }
                rows.learn_whole(item, number, turn);
            }
            (409, "type_changed", _) => {
                // Nothing was written. The form keeps what was typed and takes the new type.
                if let Some(resolved) = body.get_mut("resolved") {
                    turn.out.new_type = Some(resolved.take());
                }
                panel.message = Some(CHANGED.to_owned());
            }
            (404, ..) if panel.row.is_some() => {
                if let Some(row) = panel.row {
                    rows.item_gone(row, ITEM_GONE, view, turn);
                }
            }
            (0 | 200..=299 | 500.., ..) => {
                if panel.row.is_none() {
                    // Saving again can make a second item, which only the person can judge.
                    panel.message = Some(NO_ANSWER.to_owned());
                    rows.read(view, turn);
                } else {
                    panel.message = Some(refusal(status, &error, &body, resolved));
                    panel.unanswered.push(sent);
                }
            }
            (_, "invalid_value", _) => self.value_refused(&mut sent, &body, turn),
            _ => panel.message = Some(refusal(status, &error, &body, resolved)),
        }
        if let Some(panel) = &mut self.open {
            panel.next = None;
        }
    }

    /// Takes the answer to a save that went through. The panel closes, unless something in it is
    /// not stored.
    fn saved(
        &mut self,
        sent: FormModel,
        item: Item,
        number: u32,
        rows: &mut RowSession,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let config = turn.config;
        let Some(panel) = &mut self.open else {
            return;
        };
        let row = item.id;
        let next = panel.next.take();
        let stored = item.json();
        let from = sent.version.clone().unwrap_or_default();
        // The server leaves out the values of fields that the type no longer has.
        let outdated =
            item.has_newer_type(&config.resolved) || !not_stored(&sent, &stored).is_empty();
        let redraw = panel.become_saved(sent, &item, &stored, config);
        let typed_since = panel.is_dirty();
        if outdated {
            let form = panel.form.as_ref();
            let names = form.map_or_else(Vec::new, |form| not_stored(form, &stored));
            let names = if names.is_empty() {
                String::new()
            } else {
                format!(": {}", names.join(", "))
            };
            panel.block(format!(
                "The item was saved, but this list’s fields have changed, so some values may not \
                 have been saved{names}. Copy what you typed, then reload the page."
            ));
            panel.partly = Some(stored);
            self.outdated = true;
        } else if typed_since {
            // Someone who may only add items can't save a second time.
            let sentence = if panel.is_read_only(config) {
                TYPED_SINCE_READ_ONLY
            } else {
                TYPED_SINCE
            };
            panel.message = Some(sentence.to_owned());
        }
        if redraw {
            self.redraw();
        }
        rows.take_save(&from, item, number, turn);
        if outdated {
            rows.read(view, turn);
            return;
        }
        rows.show_saved(row, view, turn);
        // If something was typed since, the person is asked before the panel goes on.
        match next {
            Some(next) => self.go(next, rows, turn),
            None if !typed_since => self.start(Next::Close, rows, turn),
            None => {}
        }
    }

    /// Shows why the server refused a value: beside its field when it is certain which one that
    /// is and it still holds that value, and otherwise for the panel.
    fn value_refused(&mut self, sent: &mut FormModel, body: &Value, turn: &mut Turn<'_>) {
        let resolved = &turn.config.resolved;
        let Some(panel) = &mut self.open else {
            return;
        };
        let place = match blamed_column(body) {
            Some(column) => match resolved.field(column) {
                Some((field, _)) if !field.uses.hidden && !field.uses.read_only => {
                    let reason = invalid_value(body, Some(column), resolved);
                    let form = panel.form.as_mut();
                    form.and_then(|form| find_refused(form, sent, column, reason))
                }
                None if resolved.group(column).is_none() => {
                    // A field the form doesn't have was added to the type.
                    self.outdated = true;
                    panel.block(NOTHING_SAVED.to_owned());
                    return;
                }
                _ => None,
            },
            None => None,
        };
        match place {
            Some(place) => turn.effect(Effect::Focus {
                target: FocusTarget::Field(place),
            }),
            None => panel.message = Some(invalid_value(body, None, resolved)),
        }
    }
}
