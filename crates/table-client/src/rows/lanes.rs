//! Lanes by the value of a single-choice field, and moving cards between them.

use serde_json::Value;
use table_core::{Choice, ColumnKind, ResolvedField, ResolvedType, ViewMode, ViewRecord};
use uuid::Uuid;

use super::{RowSession, Save};
use crate::protocol::{Config, Lane, Lanes};

/// How many cards of a lane are shown at first, and added each time.
const LANE_CARDS: usize = 50;

/// The field the lanes come from, with its choices in lane order.
struct LaneField<'a> {
    field: &'a ResolvedField,
    choices: Vec<&'a Choice>,
}

impl<'a> LaneField<'a> {
    /// The view's lanes: the choices in its own order, then the others in the field's. `None`
    /// when it doesn't show lanes, or their field can't be shown.
    fn of(view: &ViewRecord, resolved: &'a ResolvedType) -> Option<Self> {
        let kanban = view
            .kanban
            .as_ref()
            .filter(|_| view.mode == ViewMode::Kanban)?;
        let fields = &resolved.root.fields;
        let field = fields
            .iter()
            .find(|field| field.column.id == kanban.column && !field.uses.hidden)?;
        let ColumnKind::Choice {
            multiple: false,
            choices: offered,
        } = &field.column.kind
        else {
            return None;
        };
        let ordered = kanban
            .order
            .iter()
            .filter_map(|value| offered.iter().find(|choice| choice.value == *value));
        let mut choices: Vec<&Choice> = Vec::new();
        for choice in ordered.chain(offered) {
            if !choices.iter().any(|placed| placed.value == choice.value) {
                choices.push(choice);
            }
        }
        Some(Self { field, choices })
    }

    fn movable(&self, config: &Config) -> bool {
        config.can.edit && !self.field.uses.read_only
    }

    /// Which lane a value belongs to. One that is not offered belongs to the last, without value.
    fn place(&self, value: &Value) -> usize {
        self.choices
            .iter()
            .position(|choice| value.as_str() == Some(choice.value.as_str()))
            .unwrap_or(self.choices.len())
    }
}

impl RowSession {
    /// Moves a card at once and saves that. Moving it to the lane it is in does nothing.
    pub(super) fn drop_card(
        &mut self,
        row: Uuid,
        lane: Option<String>,
        view: &ViewRecord,
        config: &Config,
    ) {
        let lanes = LaneField::of(view, &config.resolved).filter(|lanes| lanes.movable(config));
        let (Some(lanes), true) = (lanes, self.is_usable(row)) else {
            return;
        };
        let column = lanes.field.column.id;
        let value = lane.map_or(Value::Null, Value::String);
        let to = lanes.place(&value);
        let exists = value.is_null() || to < lanes.choices.len();
        if !exists || to == lanes.place(self.lane_value(row, column)) {
            return;
        }
        let waiting = self.saves.iter_mut().find(|save| {
            save.card && save.number.is_none() && (save.row, save.column) == (row, column)
        });
        if let Some(save) = waiting {
            save.value = value;
        } else if let Some(known) = self.known.get(&row) {
            self.last_save = self.last_save.saturating_add(1);
            self.saves.push(Save {
                id: self.last_save,
                number: None,
                row,
                column,
                value,
                version: known.item.version.clone(),
                card: true,
            });
        }
    }

    /// The value that places a card: where it was moved last, or else what the item holds.
    fn lane_value(&self, row: Uuid, column: Uuid) -> &Value {
        let moved = self
            .saves
            .iter()
            .rfind(|save| save.card && (save.row, save.column) == (row, column));
        match (moved, self.known.get(&row)) {
            (Some(save), _) => &save.value,
            (None, Some(known)) => known.item.value(column),
            (None, None) => &Value::Null,
        }
    }

    pub(super) fn show_more(&mut self, lane: Option<String>) {
        match self.more.iter_mut().find(|(raised, _)| *raised == lane) {
            Some((_, shown)) => *shown = shown.saturating_add(LANE_CARDS),
            None => self.more.push((lane, LANE_CARDS.saturating_mul(2))),
        }
    }

    /// The lanes with their cards, or `None` when the view doesn't show lanes.
    pub(super) fn lanes(&self, view: &ViewRecord, config: &Config) -> Option<Lanes> {
        let field = LaneField::of(view, &config.resolved)?;
        let lane = |choice: Option<&&Choice>| Lane {
            value: choice.map(|choice| choice.value.clone()),
            label: choice.map_or_else(|| "No value".to_owned(), |choice| choice.value.clone()),
            colour: choice.and_then(|choice| choice.colour.clone()),
            total: 0,
            cards: Vec::new(),
        };
        let mut lanes: Vec<Lane> = field
            .choices
            .iter()
            .map(|choice| lane(Some(choice)))
            .chain(std::iter::once(lane(None)))
            .collect();
        let column = field.field.column.id;
        for row in self.cards(view) {
            let place = field.place(self.lane_value(row, column));
            let Some(lane) = lanes.get_mut(place) else {
                continue;
            };
            lane.total = lane.total.saturating_add(1);
            let raised = self.more.iter().find(|(raised, _)| *raised == lane.value);
            if lane.cards.len() < raised.map_or(LANE_CARDS, |(_, shown)| *shown) {
                lane.cards.extend(self.row(row, None, view, config));
            }
        }
        Some(Lanes {
            column,
            movable: field.movable(config),
            lanes,
        })
    }
}
