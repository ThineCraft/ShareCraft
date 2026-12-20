//! The panel as the page draws it.

use serde_json::Value;
use table_core::ColumnKind;

use super::{Flag, PanelSession};
use crate::protocol::{Config, FlagNote, PanelScreen};

impl PanelSession {
    /// The panel, or `None` while it is closed.
    pub(crate) fn screen(&self, config: &Config) -> Option<PanelScreen> {
        let panel = self.open.as_ref()?;
        let read_only = panel.is_read_only(config);
        Some(PanelScreen {
            row: panel.row,
            heading: match panel.row {
                None => "New item",
                Some(_) if read_only => "Item",
                Some(_) => "Edit item",
            },
            title: panel.title.clone(),
            form: panel.form.clone(),
            read_only,
            saving: panel.is_saving(),
            dirty: panel.is_dirty(),
            message: match (&panel.message, &panel.blocked) {
                (Some(message), Some(blocked)) => Some(format!("{message} {blocked}")),
                (message, blocked) => message.as_ref().or(blocked.as_ref()).cloned(),
            },
            conflict: panel.conflict.clone(),
            flags: panel
                .flags
                .iter()
                .filter_map(|flag| note(flag, config))
                .collect(),
            revision: self.revision,
        })
    }
}

/// The sentence for a flag, or `None` for a field the list no longer has or a reason not known.
fn note(flag: &Flag, config: &Config) -> Option<FlagNote> {
    let (field, _) = config.resolved.field(flag.column)?;
    let text = match flag.reason.as_str() {
        "unconverted" => format!(
            "The old value ‘{}’ could not become {}. Enter a value.",
            old_text(&flag.old),
            kind_label(&field.column.kind)
        ),
        "required" => "A value is now required.".to_owned(),
        "unique" => "This value is also used by another item.".to_owned(),
        _ => return None,
    };
    Some(FlagNote {
        column: flag.column,
        text,
    })
}

fn old_text(old: &Value) -> String {
    match old {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn kind_label(kind: &ColumnKind) -> &'static str {
    match kind {
        ColumnKind::Text { .. } => "Text",
        ColumnKind::Number { .. } => "Number",
        ColumnKind::Currency { .. } => "Currency",
        ColumnKind::Date { time: false } => "Date",
        ColumnKind::Date { time: true } => "Date and time",
        ColumnKind::YesNo { .. } => "Yes or no",
        ColumnKind::Choice { .. } => "Choice",
        ColumnKind::Person { .. } => "Person",
        ColumnKind::Lookup { .. } => "Lookup",
    }
}
