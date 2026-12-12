//! Saving one changed value of an item, from its cell or by moving its card.
//!
//! The saves of one item go one at a time, since each names the version it changes and the answer
//! brings the next one.

use serde_json::{Value, json};
use table_core::{ResolvedType, ViewRecord};
use uuid::Uuid;

use super::{ITEM_GONE, Item, RowSession, cell::not_saved};
use crate::answers::{blamed, error_code, refusal};
use crate::protocol::Request;
use crate::table::Session;
use crate::views::Turn;

/// One value to store in an item.
#[derive(Debug)]
pub(super) struct Save {
    pub(super) id: u32,
    /// Its request, or `None` while it waits for an earlier save of the item.
    pub(super) number: Option<u32>,
    pub(super) row: Uuid,
    pub(super) column: Uuid,
    pub(super) value: Value,
    /// The version of the item it changes.
    pub(super) version: String,
    /// Whether it moves a card, and is not from a cell.
    pub(super) card: bool,
}

impl RowSession {
    /// Sends each save whose item has no other one out.
    pub(super) fn send_saves(&mut self, turn: &mut Turn<'_>) {
        let mut busy: Vec<Uuid> = self
            .saves
            .iter()
            .filter(|save| save.number.is_some())
            .map(|save| save.row)
            .collect();
        // A card moved away and back while its first move was saved is where it should be.
        let known = &self.known;
        self.saves.retain(|save| {
            let stored = known
                .get(&save.row)
                .map(|known| known.item.value(save.column));
            !save.card || busy.contains(&save.row) || stored != Some(&save.value)
        });
        for save in &mut self.saves {
            if save.number.is_none() && !busy.contains(&save.row) {
                let request = Request::PatchRow {
                    id: save.row,
                    body: json!({
                        "values": { save.column.to_string(): save.value },
                        "version": save.version
                    }),
                };
                save.number = Some(turn.out.send(Session::Rows, request, false));
                busy.push(save.row);
            }
        }
    }

    pub(super) fn save_answered(
        &mut self,
        save: Save,
        number: u32,
        status: u16,
        mut body: Value,
        view: &ViewRecord,
        turn: &mut Turn<'_>,
    ) {
        let resolved = &turn.config.resolved;
        let error = error_code(&body);
        match (status, error.as_str(), Item::read(&mut body)) {
            (200..=299, _, Some(item)) => {
                self.rebase(&save, &item.version);
                self.learn_whole(item, number, turn);
                self.item_saved(save.row, view, turn);
                turn.say(if save.card {
                    "The card was moved."
                } else {
                    "The field was saved."
                });
            }
            (409, "item_changed", Some(item)) => {
                let result = if save.card {
                    self.return_card(save.row);
                    "The card was returned to its current lane."
                } else {
                    "Their value is shown."
                };
                turn.say(format!(
                    "{} saved this item meanwhile. {result}",
                    item.saved_by()
                ));
                self.learn_whole(item, number, turn);
            }
            (404, ..) => {
                self.forget(save.row);
                turn.say(ITEM_GONE);
                self.read(view, turn);
            }
            _ => {
                let own = (!save.card).then_some(save.column);
                let reason = if error == "invalid_value" {
                    invalid_value(&body, own, resolved)
                } else {
                    refusal(status, &error, &body, resolved)
                };
                let cell = self.cell.as_mut();
                if save.card {
                    self.return_card(save.row);
                    turn.say(format!("The card was not moved. {reason}"));
                } else if let Some(cell) = cell.filter(|cell| cell.save == Some(save.id)) {
                    cell.save = None;
                    cell.next = None;
                    cell.reason = Some(reason);
                } else {
                    turn.say(format!("{} {reason}", not_saved(save.column, resolved)));
                }
                return;
            }
        }
        let closed = self.cell.take_if(|cell| cell.save == Some(save.id));
        if let Some((row, column)) = closed.and_then(|cell| cell.next) {
            self.start_cell(row, column, view, turn.config);
        }
    }

    /// After `save` made `version` of the version it names, what else was based on that one goes
    /// on from the new one: only the person's own change is between them.
    fn rebase(&mut self, save: &Save, version: &str) {
        let cell = self.cell.iter_mut();
        let cell = cell.map(|cell| (cell.row, &mut cell.version));
        let saves = self.saves.iter_mut();
        let saves = saves.map(|save| (save.row, &mut save.version));
        let deletions = self.deletions.iter_mut();
        let deletions = deletions.map(|deletion| (deletion.row, &mut deletion.version));
        for (row, based_on) in cell.chain(saves).chain(deletions) {
            if row == save.row && *based_on == save.version {
                version.clone_into(based_on);
            }
        }
    }

    /// Gives up the moves of a card, which shows it in the lane of its stored value.
    fn return_card(&mut self, row: Uuid) {
        self.saves.retain(|save| !save.card || save.row != row);
    }
}

/// Why the server refused a value. It names the field, unless that is the cell's `own`.
fn invalid_value(body: &Value, own: Option<Uuid>, resolved: &ResolvedType) -> String {
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("Check this item’s values.");
    match blamed(body, resolved).filter(|field| Some(field.column.id) != own) {
        Some(field) => format!("{}: {reason}", field.column.name),
        None => reason.to_owned(),
    }
}
