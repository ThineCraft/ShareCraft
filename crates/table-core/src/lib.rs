//! The list view and field rules, shared by the server and the browser.
//!
//! This crate holds what a list's columns, content types and saved views mean, and what fits
//! what. It reads no clock, network or page, and depends on no storage or server crate, so the
//! same code can be built for the browser. Dates and numbers are checked here; formatting them
//! for a person stays with the page.

mod dates;
mod draft;
mod fields;
mod fit;
mod form;
mod values;
mod views;

pub use dates::{count_bounds, period_bounds};
pub use draft::{Draft, condition};
pub use fields::{
    Author, Choice, ColumnKind, ColumnRecord, Decimal, FieldUse, Level, ParseDecimalError,
    ResolvedField, ResolvedGroup, ResolvedType, Stamp, field_in, group_in, valid_name,
};
pub use fit::{
    BoundValue, bound_parses, check_view, chips_default, condition_fits, default_view,
    fields_fingerprint, fit_view, parse_bound, sortable,
};
pub use form::{FormEntry, FormField, FormGroup, FormModel, MAX_GROUP_ENTRIES, Place};
pub use values::{DecimalParts, check_plain, compare_decimal, missing, parse_typed};
pub use views::{
    Chips, Condition, Direction, Filter, Kanban, MAX_RELATIVE_COUNT, RelativePeriod, SortKey, Unit,
    ViewColumn, ViewMode, ViewRecord, ViewShapeError,
};
