//! What each change does to a view's settings, and which names a view can have.

use table_core::{
    Filter, Kanban, MAX_COLUMN_WIDTH, MAX_PINNED_ITEMS, MAX_SORT_KEYS, MIN_COLUMN_WIDTH,
    ResolvedType, SortKey, ViewColumn, ViewMode, ViewRecord, chips_default, valid_name,
};
use uuid::Uuid;

use super::{Key, ViewSession};
use crate::protocol::Event;

/// The most characters a view's name may have.
const MAX_NAME_CHARS: usize = 120;
/// Shown when a view can't have the name.
pub(super) const BAD_NAME: &str = "Enter a name of 1 to 120 characters. It can’t end with a dot \
                                   or contain any of these: \" * : < > ? / \\ |";

impl ViewSession {
    /// Makes the change `event` asks for in `view`, the open view's settings.
    ///
    /// # Errors
    /// Returns the sentence to show when the change is refused.
    pub(super) fn edit(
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
}

/// `name` without surrounding spaces, if a view can have it.
pub(super) fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    valid_name(name).then(|| name.to_owned())
}

/// The first of `name (2)`, `name (3)` … that is not `taken`. `name` is shortened when the result
/// would be too long.
pub(super) fn free_name(name: &str, taken: &[&str]) -> String {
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
