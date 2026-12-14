//! The view bar as the page draws it.

use table_core::{ViewRecord, default_view};

use super::{Key, Load, Slot, Step, ViewSession};
use crate::protocol::{Command, Config, LoadState, Menu, MenuView, SaveState, ViewsScreen};

/// The largest request body sent while the page is closing. Browsers allow about 64 KB in all.
const MAX_LEAVING_BYTES: usize = 60_000;

impl Slot {
    /// The bytes of the body `{"view":...,"version":...}` that would save this view.
    fn body_bytes(&self) -> usize {
        let view = serde_json::to_string(&self.view).map_or(0, |text| text.len());
        let version = match &self.stored {
            Some(stored) => stored.version.to_string().len(),
            None => "null".len(),
        };
        r#"{"view":,"version":}"#.len() + view + version
    }
}

impl ViewSession {
    pub(crate) fn screen(&self, config: &Config) -> ViewsScreen {
        let resolved = &config.resolved;
        let state = match self.load {
            Load::Start | Load::Asked(_) => LoadState::Loading,
            Load::Failed => LoadState::Failed,
            Load::Ready => LoadState::Ready,
        };
        let shown = self.shown(resolved).filter(|_| state == LoadState::Ready);
        let Some((current, dropped)) = shown else {
            return ViewsScreen {
                state,
                current: default_view(resolved),
                title: String::new(),
                changed: false,
                menu: Menu::default(),
                note: None,
                dropped: 0,
                save: SaveState::Saved,
                cannot_finish: false,
                commands: Vec::new(),
            };
        };
        let menu = self.menu(&default_view(resolved));
        // A copy goes by its shared view's name, whatever name it is stored under.
        let title = menu
            .shared
            .iter()
            .find(|entry| entry.open)
            .map_or_else(|| current.name.clone(), |entry| entry.name.clone());
        let (save, cannot_finish) = self.save_state();
        ViewsScreen {
            state,
            current,
            title,
            changed: matches!(self.open, Key::Shared(_)) && self.slot(self.open).is_some(),
            menu,
            note: self.note(resolved),
            dropped,
            save,
            cannot_finish,
            commands: Command::ALL
                .into_iter()
                .filter(|command| self.allows(*command, config.can))
                .collect(),
        }
    }

    fn menu(&self, all_items: &ViewRecord) -> Menu {
        let entry = |key: Key, name: &str| MenuView {
            id: key.id(),
            name: name.to_owned(),
            changed: matches!(key, Key::Shared(_)) && self.slot(key).is_some(),
            default: key == Key::Shared(self.default_view),
            open: key == self.open,
        };
        Menu {
            shared: std::iter::once(entry(Key::Shared(None), &all_items.name))
                .chain(
                    self.shared
                        .iter()
                        .map(|view| entry(Key::Shared(Some(view.id)), &view.name)),
                )
                .collect(),
            own: self
                .slots
                .iter()
                .filter(|slot| matches!(slot.key, Key::Own(_)))
                .map(|slot| entry(slot.key, &slot.view.name))
                .collect(),
        }
    }

    /// The state of the saves of all views, since leaving the page would lose any of them, and
    /// whether leaving now would lose one.
    fn save_state(&self) -> (SaveState, bool) {
        let failed = self
            .slots
            .iter()
            .any(|slot| matches!(slot.step, Step::Failed));
        let saving = self.action.is_some() || self.slots.iter().any(Slot::is_out);
        let waiting: Vec<usize> = self
            .slots
            .iter()
            .filter(|slot| matches!(slot.step, Step::Idle | Step::Waiting) && slot.unsaved())
            .map(Slot::body_bytes)
            .collect();
        let state = if failed {
            SaveState::Failed
        } else if saving {
            SaveState::Saving
        } else if waiting.is_empty() {
            SaveState::Saved
        } else {
            SaveState::Waiting
        };
        let too_large = waiting.iter().sum::<usize>() > MAX_LEAVING_BYTES;
        (state, failed || saving || too_large)
    }
}
