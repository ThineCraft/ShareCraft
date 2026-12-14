//! Changing the form: typing, choosing, and the entries of groups.

use serde_json::Value;
use table_core::{Place, REQUIRED, missing};

use super::{Panel, PanelSession};
use crate::protocol::{Config, Event};
use crate::rows::cell::read_entered;

impl PanelSession {
    /// Handles an event that changes the form. What is typed during a save counts too.
    pub(super) fn edit(&mut self, event: Event, config: &Config) {
        let open = self.open.as_mut();
        let Some(panel) = open.filter(|panel| !panel.is_read_only(config)) else {
            return;
        };
        let Some(form) = &mut panel.form else {
            return;
        };
        let changed = match event {
            Event::SetValue { place, value } => {
                panel.enter(&place, value);
                return;
            }
            Event::SetTyped { place, text } => {
                panel.enter(&place, Value::String(text));
                return;
            }
            Event::AddEntry { group, parent } => {
                form.add_entry(group, parent.as_deref()).map(|_| true)
            }
            Event::MoveEntry { key, to } => Ok(form.move_entry(&key, to)),
            Event::RemoveEntry { key } => Ok(form.remove_entry(&key)),
            _ => Ok(false),
        };
        match changed {
            Ok(true) => {
                panel.message = None;
                self.redraw();
            }
            Ok(false) => {}
            Err(reason) => panel.message = Some(reason),
        }
    }
}

impl Panel {
    /// Puts a value in a field and checks it. One that can't be used stays as it was entered,
    /// with the reason.
    fn enter(&mut self, place: &Place, value: Value) {
        let field = self.form.as_mut().and_then(|form| form.field_mut(place));
        let Some(field) = field.filter(|field| !field.uses.hidden && !field.uses.read_only) else {
            return;
        };
        match read_entered(&field.column.kind, &value) {
            Ok(value) => {
                let empty = field.uses.required && missing(&value);
                field.error = empty.then(|| REQUIRED.to_owned());
                field.value = value;
            }
            Err(reason) => {
                field.error = Some(reason);
                field.value = value;
            }
        }
    }
}
