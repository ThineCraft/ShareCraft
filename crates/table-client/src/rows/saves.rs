//! Saving one changed value of an item, from its cell or by moving its card.
//!
//! The saves of one item go one at a time, since each names the version it changes and the answer
//! brings the next one.

use serde_json::{Value, json};
use table_core::{ViewMode, ViewRecord};
use uuid::Uuid;

use super::{ITEM_GONE, Item, RowSession, cell::not_saved};
use crate::answers::{error_code, invalid_value, refusal};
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
    /// Sends each save whose item has no other one out. `panel` is the item the panel is saving.
    pub(super) fn send_saves(&mut self, panel: Option<Uuid>, turn: &mut Turn<'_>) {
        let mut busy: Vec<Uuid> = self
            .saves
            .iter()
            .filter(|save| save.number.is_some())
            .map(|save| save.row)
            .chain(panel)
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
                self.take_save(&save.version, item, number, turn);
                // That can move the item to a window of the lanes that was read before, so they
                // are read again if they are being read, or were without finding it.
                if view.mode == ViewMode::Kanban
                    && (self.query.is_some() || !self.is_listed(save.row))
                {
                    self.read(view, turn);
                }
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
            (404, ..) => self.item_gone(save.row, ITEM_GONE, view, turn),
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

    /// Takes the answer to a save made here, from a cell, a card or the panel. `from` is the
    /// version the save changed. What else was based on that one goes on from the new one, since
    /// only the person's own change is between them.
    pub(crate) fn take_save(&mut self, from: &str, item: Item, number: u32, turn: &Turn<'_>) {
        let (id, version) = (item.id, &item.version);
        let cell = self.cell.iter_mut();
        let cell = cell.map(|cell| (cell.row, &mut cell.version));
        let saves = self.saves.iter_mut();
        let saves = saves.map(|save| (save.row, &mut save.version));
        let deletions = self.deletions.iter_mut();
        let deletions = deletions.map(|deletion| (deletion.row, &mut deletion.version));
        for (row, based_on) in cell.chain(saves).chain(deletions) {
            if row == id && *based_on == from {
                version.clone_into(based_on);
            }
        }
        self.saved.insert(id);
        self.learn_whole(item, number, turn);
    }

    /// Gives up the moves of a card, which shows it in the lane of its stored value.
    fn return_card(&mut self, row: Uuid) {
        self.saves.retain(|save| !save.card || save.row != row);
    }
}
