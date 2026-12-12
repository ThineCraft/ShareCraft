//! The list view and field rules, shared by the server and the browser.
//!
//! This crate holds what a list's columns, content types and saved views mean, and what fits
//! what. It reads no clock, network or page, and depends on no storage or server crate, so the
//! same code can be built for the browser. Dates and numbers are checked here; formatting them
//! for a person stays with the page.

mod fields;
mod fit;
mod views;

pub use fields::{
    Author, Choice, ColumnKind, ColumnRecord, Decimal, FieldUse, Level, ParseDecimalError,
    ResolvedField, ResolvedGroup, ResolvedType, Stamp, field_in, group_in, valid_name,
};
pub use fit::{
    BoundValue, bound_parses, check_view, condition_fits, default_view, fit_view, parse_bound,
    sortable,
};
pub use views::{
    Condition, Filter, Kanban, RelativePeriod, SortKey, ViewColumn, ViewMode, ViewRecord,
    ViewShapeError,
};
