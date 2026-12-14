//! The panel as the page draws it.

use super::PanelSession;
use crate::protocol::{Config, PanelScreen};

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
            revision: self.revision,
        })
    }
}
