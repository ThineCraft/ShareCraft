//! Editing a value in its cell.

use serde_json::Value;
use table_core::{
    ColumnKind, REQUIRED, ResolvedField, ResolvedType, ViewMode, ViewRecord, check_plain, missing,
    parse_typed,
};
use uuid::Uuid;

use super::{RowSession, Save, screen::columns};
use crate::protocol::{Can, Config};
use crate::views::Turn;

/// The cell being edited.
#[derive(Debug)]
pub(super) struct Cell {
    pub(super) row: Uuid,
    pub(super) column: Uuid,
    /// The value when the cell was opened.
    pub(super) value: Value,
    /// The item's version when the cell was opened. The save names it, so the person is told when
    /// someone else saved the item since, even if the new rows are already on screen.
    pub(super) version: String,
    pub(super) reason: Option<String>,
    /// The save of its value, while that is out or waiting.
    pub(super) save: Option<u32>,
    /// The cell to open once this one is saved.
    pub(super) next: Option<(Uuid, Uuid)>,
}

impl Cell {
    pub(super) fn is_saving(&self) -> bool {
        self.save.is_some()
    }
}

impl RowSession {
    pub(super) fn start_cell(
        &mut self,
        row: Uuid,
        column: Uuid,
        view: &ViewRecord,
        config: &Config,
    ) {
        let allowed = view.mode == ViewMode::Table
            && columns(view, &config.resolved)
                .any(|(shown, field)| shown.column == column && editable(field, config.can));
        let Some(known) = self
            .known
            .get(&row)
            .filter(|_| allowed && self.is_usable(row))
        else {
            return;
        };
        match &mut self.cell {
            Some(open) if open.is_saving() => open.next = Some((row, column)),
            Some(open) if open.reason.is_some() || (open.row, open.column) == (row, column) => {}
            cell => {
                *cell = Some(Cell {
                    row,
                    column,
                    value: known.item.value(column).clone(),
                    version: known.item.version.clone(),
                    reason: None,
                    save: None,
                    next: None,
                });
            }
        }
    }

    pub(super) fn finish_cell(&mut self, value: Value, config: &Config) {
        // A row that is being deleted is not saved beside that.
        let usable = self
            .cell
            .as_ref()
            .is_some_and(|cell| self.is_usable(cell.row));
        let open = self.cell.as_mut().filter(|cell| !cell.is_saving());
        let Some(cell) = open.filter(|_| usable) else {
            return;
        };
        let Some((field, _)) = config.resolved.field(cell.column) else {
            return;
        };
        match entered(field, &cell.value, &value) {
            Ok(None) => self.cell = None,
            Ok(Some(value)) => {
                self.last_save = self.last_save.saturating_add(1);
                cell.reason = None;
                cell.save = Some(self.last_save);
                self.saves.push(Save {
                    id: self.last_save,
                    number: None,
                    row: cell.row,
                    column: cell.column,
                    value,
                    version: cell.version.clone(),
                    card: false,
                });
            }
            Err(reason) => cell.reason = Some(reason),
        }
    }

    /// Closes the cell when its row or column is no longer on screen. A save of it goes on. The
    /// person is told when a refused value goes with the cell. One that was only opened loses
    /// nothing, since the page finishes a cell with what was typed before it does anything else.
    pub(super) fn settle_cell(&mut self, view: &ViewRecord, turn: &mut Turn<'_>) {
        let resolved = &turn.config.resolved;
        let listed = &self.listed;
        let gone = self.cell.take_if(|cell| {
            view.mode != ViewMode::Table
                || !listed.has(cell.row)
                || !columns(view, resolved).any(|(shown, _)| shown.column == cell.column)
        });
        if let Some(cell) = gone.filter(|cell| cell.reason.is_some()) {
            turn.say(not_saved(cell.column, resolved));
        }
    }
}

/// The sentence for a value that was lost.
pub(super) fn not_saved(column: Uuid, resolved: &ResolvedType) -> String {
    let name = resolved
        .field(column)
        .map_or("The field", |(field, _)| field.column.name.as_str());
    format!("{name} was not saved.")
}

/// Whether the person may edit the field's values in their cells. The other kinds need the item
/// panel.
pub(super) fn editable(field: &ResolvedField, can: Can) -> bool {
    can.edit
        && !field.uses.read_only
        && matches!(
            field.column.kind,
            ColumnKind::Text {
                multiline: false,
                ..
            } | ColumnKind::Number { .. }
                | ColumnKind::Currency { .. }
                | ColumnKind::Date { time: false }
                | ColumnKind::YesNo { .. }
                | ColumnKind::Choice {
                    multiple: false,
                    ..
                }
        )
}

/// Reads what the person entered in a field, in its cell or in the panel: typed text, or the value
/// itself for choices, yes/no, people and lookups. The server checks people and lookups.
///
/// # Errors
/// Returns the sentence to show when it can't be used.
pub(crate) fn read_entered(kind: &ColumnKind, value: &Value) -> Result<Value, String> {
    match (kind, value) {
        // A choice is taken as it is, because reading it as typed text would trim it.
        (ColumnKind::Choice { .. } | ColumnKind::YesNo { .. }, _) => check_plain(kind, value),
        (_, Value::String(typed)) => parse_typed(kind, typed),
        (ColumnKind::Person { .. } | ColumnKind::Lookup { .. }, _) => Ok(value.clone()),
        _ => check_plain(kind, value),
    }
}

/// The value to save when a cell that held `before` is finished with `value`, or `None` when that
/// changes nothing. A value the field no longer allows may stay as it is.
///
/// # Errors
/// Returns the sentence to show in the cell when the value can't be used.
fn entered(field: &ResolvedField, before: &Value, value: &Value) -> Result<Option<Value>, String> {
    let unchanged = |value: &Value| value == before || (missing(value) && missing(before));
    if unchanged(value) {
        return Ok(None);
    }
    let value = read_entered(&field.column.kind, value)?;
    if unchanged(&value) {
        Ok(None)
    } else if field.uses.required && missing(&value) {
        Err(REQUIRED.to_owned())
    } else {
        Ok(Some(value))
    }
}
