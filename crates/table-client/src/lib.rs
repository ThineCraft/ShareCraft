#![forbid(unsafe_code)]
//! The list page's logic, compiled to WebAssembly.
//!
//! Everything crosses to JavaScript as JSON text. The rules live in [`table`] and [`protocol`] as
//! plain Rust, so ordinary tests run them; this file only exposes them to JavaScript.

mod answers;
mod panel;
pub mod protocol;
mod rows;
pub mod table;
mod views;

use table::{Table, filter_condition_text, relative_days_text};
use wasm_bindgen::prelude::*;

/// The version of the messages between the page and this build. `web/table-wasm.js` checks it.
const PROTOCOL_VERSION: u32 = 1;

/// The version of the messages this build speaks.
#[wasm_bindgen]
#[must_use]
pub fn protocol() -> u32 {
    PROTOCOL_VERSION
}

/// One list's table. Its state lives here between events.
#[wasm_bindgen]
pub struct TableClient {
    table: Table,
}

#[wasm_bindgen]
impl TableClient {
    /// A table for a list. `config` is a `Config` as JSON.
    ///
    /// # Errors
    /// Throws a JavaScript error when `config` cannot be read.
    #[wasm_bindgen(constructor)]
    pub fn new(config: &str) -> Result<TableClient, JsError> {
        let table = Table::from_json(config).map_err(|error| JsError::new(&error.to_string()))?;
        Ok(Self { table })
    }

    /// Handles one event, given as JSON, and returns the update as JSON.
    pub fn handle(&mut self, event: &str) -> String {
        self.table.handle_text(event)
    }
}

/// The condition a filter dialog's draft stands for. Returns JSON `{"ok":true,"condition":...}`
/// or `{"ok":false,"reason":...}`.
#[wasm_bindgen]
#[must_use]
pub fn filter_condition(kind: &str, draft: &str) -> String {
    filter_condition_text(kind, draft)
}

/// The first and last day of a relative date condition, both inclusive, as JSON. Returns `null`
/// for anything else.
#[wasm_bindgen]
#[must_use]
pub fn relative_days(condition: &str, today: &str) -> String {
    relative_days_text(condition, today)
}
