//! The rows as the page draws them.

use table_core::{
    ColumnKind, ResolvedField, ResolvedType, ViewColumn, ViewMode, ViewRecord, chips_default,
    sortable,
};
use uuid::Uuid;

use super::{Detail, RowSession, cell::editable, count, has_details, pages};
use crate::protocol::{
    CellEdit, Chip, ChipList, Config, Details, HeadCell, HeadSort, LoadState, Row, RowCommand,
    RowsScreen,
};

/// The table's columns: those of the view that are visible fields of the item itself.
pub(super) fn columns<'a>(
    view: &'a ViewRecord,
    resolved: &'a ResolvedType,
) -> impl Iterator<Item = (&'a ViewColumn, &'a ResolvedField)> {
    view.columns.iter().filter_map(|shown| {
        let fields = &resolved.root.fields;
        let field = fields
            .iter()
            .find(|field| field.column.id == shown.column && !field.uses.hidden)?;
        Some((shown, field))
    })
}

impl RowSession {
    /// The rows of `view`, or no rows while there is none. `views` says how far loading it is.
    pub(crate) fn screen(
        &self,
        view: Option<&ViewRecord>,
        views: LoadState,
        config: &Config,
    ) -> RowsScreen {
        let Some(view) = view else {
            return RowsScreen {
                state: views,
                message: None,
                columns: Vec::new(),
                rows: Vec::new(),
                pinned: Vec::new(),
                total: 0,
                page: 1,
                pages: 1,
                first: 0,
                last: 0,
                details: Vec::new(),
                cell: None,
                lanes: None,
                chips: None,
            };
        };
        let state = if self.query.is_some() {
            LoadState::Loading
        } else if self.failed.is_some() {
            LoadState::Failed
        } else {
            LoadState::Ready
        };
        let listed = &self.listed;
        let in_lanes = view.mode == ViewMode::Kanban;
        let items = self.items(view);
        let first = listed.offset.saturating_add(1);
        let (page, pages) = if in_lanes {
            (1, 1)
        } else {
            let size = listed.size.unwrap_or(i64::from(view.page_size));
            // The page of the first row is how many pages there are up to it.
            (pages(first, size), pages(listed.total, size))
        };
        let table = if in_lanes { &[] } else { items };
        let pinned = if in_lanes { &[] } else { &*listed.pinned };
        RowsScreen {
            state,
            message: self.failed.clone(),
            columns: head(view, config),
            rows: (unsigned(first)..)
                .zip(table)
                .filter_map(|(number, row)| self.row(*row, Some(number), view, config))
                .collect(),
            pinned: pinned
                .iter()
                .filter_map(|row| self.row(*row, None, view, config))
                .collect(),
            total: unsigned(listed.total),
            page: u32::try_from(page).unwrap_or(u32::MAX),
            pages: u32::try_from(pages).unwrap_or(u32::MAX),
            first: if items.is_empty() { 0 } else { unsigned(first) },
            last: if items.is_empty() {
                0
            } else {
                unsigned(listed.offset.saturating_add(count(items)))
            },
            details: self.details.iter().map(Detail::screen).collect(),
            cell: self.cell.as_ref().map(|cell| CellEdit {
                row: cell.row,
                column: cell.column,
                value: cell.value.clone(),
                reason: cell.reason.clone(),
                saving: cell.is_saving(),
            }),
            lanes: self.lanes(view, config),
            chips: self.chips(view, config),
        }
    }

    /// The rows that are not pinned. Until the page of a table is read after lanes, which have
    /// every row, only as many as a page holds.
    fn items(&self, view: &ViewRecord) -> &[Uuid] {
        let items = &self.listed.items;
        let size = usize::from(view.page_size);
        if self.listed.size.is_some() || view.mode == ViewMode::Kanban {
            items
        } else {
            items.get(..size).unwrap_or(items)
        }
    }

    /// Every row on screen once, the pinned ones first.
    pub(super) fn cards(&self, view: &ViewRecord) -> impl Iterator<Item = Uuid> {
        let pinned = &self.listed.pinned;
        let others = self.items(view).iter().filter(|row| !pinned.contains(row));
        pinned.iter().chain(others).copied()
    }

    pub(super) fn row(
        &self,
        id: Uuid,
        number: Option<u64>,
        view: &ViewRecord,
        config: &Config,
    ) -> Option<Row> {
        let item = &self.known.get(&id)?.item;
        let fields = &config.resolved.root.fields;
        let title = fields
            .iter()
            .find(|field| matches!(field.column.kind, ColumnKind::Text { .. }))
            .and_then(|field| item.value(field.column.id).as_str())
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or("Untitled item");
        let pin = if view.pinned.contains(&id) {
            RowCommand::Unpin
        } else {
            RowCommand::Pin
        };
        let commands = [
            (RowCommand::Details, has_details(view, config)),
            (RowCommand::Edit, config.can.edit),
            (RowCommand::History, true),
            (pin, true),
            (RowCommand::Delete, config.can.delete),
        ];
        Some(Row {
            number,
            id,
            version: item.version.clone(),
            title: title.to_owned(),
            values: item.values.clone(),
            commands: commands
                .into_iter()
                .filter_map(|(command, allowed)| allowed.then_some(command))
                .collect(),
        })
    }

    /// The chips, or `None` when the view doesn't show them.
    fn chips(&self, view: &ViewRecord, config: &Config) -> Option<ChipList> {
        if view.mode != ViewMode::Chips {
            return None;
        }
        let resolved = &config.resolved;
        let chips = view.chips.clone().or_else(|| chips_default(resolved))?;
        let colour = chips.colour.and_then(|column| resolved.field(column));
        let choices = match colour.map(|(field, _)| &field.column.kind) {
            Some(ColumnKind::Choice { choices, .. }) => choices.as_slice(),
            _ => &[],
        };
        let chip = |row: Uuid| {
            let item = &self.known.get(&row)?.item;
            let choice = chips
                .colour
                .and_then(|column| item.value(column).as_str())
                .map(str::to_owned);
            let offered = choices
                .iter()
                .find(|offered| Some(&offered.value) == choice.as_ref());
            Some(Chip {
                row,
                label: item.value(chips.label).clone(),
                colour: offered.and_then(|offered| offered.colour.clone()),
                choice,
            })
        };
        Some(ChipList {
            chips: self.cards(view).filter_map(chip).collect(),
            label: chips.label,
            colour: chips.colour,
        })
    }
}

impl Detail {
    fn screen(&self) -> Details {
        Details {
            row: self.row,
            state: if self.number.is_some() {
                LoadState::Loading
            } else if self.failed.is_some() {
                LoadState::Failed
            } else {
                LoadState::Ready
            },
            message: self.failed.clone(),
            groups: self.groups.clone(),
        }
    }
}

fn head(view: &ViewRecord, config: &Config) -> Vec<HeadCell> {
    columns(view, &config.resolved)
        .map(|(shown, field)| HeadCell {
            column: field.column.clone(),
            width: shown.width,
            sort: (1..)
                .zip(&view.sort)
                .find(|(_, key)| key.column == shown.column)
                .map(|(priority, key)| HeadSort {
                    descending: key.descending,
                    priority,
                }),
            filtered: view
                .filters
                .iter()
                .any(|filter| filter.column == shown.column),
            sortable: sortable(&config.resolved, shown.column),
            editable: editable(field, config.can),
        })
        .collect()
}

fn unsigned(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}
