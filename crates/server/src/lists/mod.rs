//! Lists and their content types.

pub mod schema;
pub mod structure;
pub mod tables;

use records::{AccessError, DbError};
use revisions::{CheckpointError, ItemRecord};
use uuid::Uuid;

#[allow(unused_imports)]
pub use structure::{ResolvedField, ResolvedGroup, ResolvedType, StructureError, resolve};

/// Why a list, column, content-type, or item operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
    /// The actor cannot see or change the requested definition.
    #[error("access: {0}")]
    Access(#[from] AccessError),
    /// A content type does not resolve to a valid structure.
    #[error("structure: {0}")]
    Structure(#[from] StructureError),
    /// An item value is not allowed by its column.
    #[error("invalid value for column {column}: {reason}")]
    InvalidValue {
        /// The column whose value is invalid.
        column: Uuid,
        /// Why the value is invalid.
        reason: String,
    },
    /// The item changed after the caller read it.
    #[error("the item changed")]
    ItemChanged(Box<ItemRecord>),
    /// The content type changed after the caller read it.
    #[error("the content type changed")]
    TypeChanged,
    /// The submitted item is larger than the one-mebibyte limit.
    #[error("the item is too large")]
    TooLarge,
    /// The list cannot safely accept writes until its mirror is repaired.
    #[error("the list is unavailable")]
    Unavailable,
    /// This column-kind change is deferred to the conversion plan.
    #[error("changing this column kind is not available yet")]
    KindChange,
    /// Git could not read or store the authoritative record.
    #[error("Git: {0}")]
    Git(#[from] CheckpointError),
    /// PostgreSQL could not read or mirror the record.
    #[error("database: {0}")]
    Db(#[from] DbError),
}
