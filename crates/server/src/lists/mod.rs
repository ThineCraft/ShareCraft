//! Lists and their content types.

pub mod cache;
#[cfg(feature = "list-generator")]
pub mod generator;
pub mod items;
pub mod migrate;
pub mod reconcile;
pub mod schema;
pub mod search;
pub mod shown;
pub mod structure;
pub mod structure_edit;
pub mod tables;
pub mod upgrade;
pub mod usage;
pub mod values;
pub mod views;
pub mod worker;

use records::{AccessError, DbError};
use revisions::{CheckpointError, ItemRecord, ViewRecord};
use uuid::Uuid;

pub(crate) mod locks {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};

    use tokio::sync::OwnedMutexGuard;
    use uuid::Uuid;

    /// Takes the in-process serialization lock for one list.
    pub async fn one(list: Uuid) -> OwnedMutexGuard<()> {
        static LOCKS: OnceLock<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
        let lock = Arc::clone(
            LOCKS
                .get_or_init(Mutex::default)
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(list)
                .or_default(),
        );
        lock.lock_owned().await
    }
}

#[allow(unused_imports)]
pub use structure::{
    ResolvedField, ResolvedGroup, ResolvedType, StructureError, resolve, resolve_for_serving,
};

/// Why a list, column, content-type, or item operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
    /// The actor cannot see or change the requested definition.
    #[error("access: {0}")]
    Access(#[from] AccessError),
    /// A content type does not resolve to a valid structure.
    #[error("structure: {0}")]
    Structure(#[from] StructureError),
    /// A submitted column or group definition is invalid.
    #[error("invalid structure for field {field}: {reason}")]
    InvalidStructure {
        /// The column or group whose definition is invalid.
        field: Uuid,
        /// Why the definition is invalid.
        reason: String,
    },
    /// An item value is not allowed by its column.
    #[error("invalid value for column {column}: {reason}")]
    InvalidValue {
        /// The column whose value is invalid.
        column: Uuid,
        /// Why the value is invalid.
        reason: String,
    },
    /// The item changed after the caller read it; carries the accepted item and version.
    #[error("the item changed")]
    ItemChanged {
        /// The current accepted item.
        item: Box<ItemRecord>,
        /// The current accepted version.
        version: String,
    },
    /// The content type changed after the caller read it.
    #[error("the content type changed")]
    TypeChanged,
    /// An item save gave a value for a field that the content type lost after the version the
    /// caller read; carries the current resolved type. Nothing was written.
    #[error("the content type changed under the item")]
    ItemTypeChanged {
        /// The type as it is now.
        resolved: Box<ResolvedType>,
    },
    /// The requested list's type chain contains a definition that failed reconciliation.
    #[error("the list's content type is broken")]
    TypeBroken,
    /// A list-route cursor or other transport-level setting is invalid.
    #[error("the list request is invalid")]
    InvalidRequest,
    /// The list's generated tables changed while this item was being saved; retry later.
    #[error("the list structure is pending")]
    StructurePending,
    /// The submitted item is larger than the one-mebibyte limit.
    #[error("the item is too large")]
    TooLarge,
    /// The list cannot safely accept writes until its mirror is repaired.
    #[error("the list is unavailable")]
    Unavailable,
    /// Another content type visible at the site already has the name.
    #[error("a content type already has that name")]
    TypeNameTaken,
    /// No rule turns the old column's values into the new column's kind.
    #[error("no conversion between the two column kinds")]
    NoConversion,
    /// This column-kind change is deferred to the conversion plan.
    #[error("changing this column kind is not available yet")]
    KindChange,
    /// A view's shape, column, condition, sort key, or paging is invalid.
    #[error("invalid view")]
    InvalidView {
        /// The column responsible, when one is known.
        column: Option<Uuid>,
    },
    /// The requested time zone is not in the bundled time-zone database.
    #[error("invalid time zone")]
    InvalidTimeZone,
    /// Shared view settings changed after the caller read them.
    #[error("the shared views changed")]
    ViewsChanged {
        /// Current shared views.
        shared: Vec<ViewRecord>,
        /// Current default shared view.
        default_view: Option<Uuid>,
        /// Current optimistic version.
        views_version: u32,
    },
    /// A personal view changed after the caller read it.
    #[error("the personal view changed")]
    ViewChanged(i32),
    /// Another personal view has the same name.
    #[error("a personal view already has that name")]
    ViewNameTaken,
    /// The caller already has an automatic copy of this shared view, or of All items.
    #[error("an automatic copy of this view already exists")]
    CopyExists {
        /// The stored copy.
        view: Box<ViewRecord>,
        /// Its current optimistic version.
        version: i32,
    },
    /// The shared view being published over is no longer the one the caller's copy was based on,
    /// or no longer exists.
    #[error("the shared view changed")]
    SharedViewChanged {
        /// Current shared views.
        shared: Vec<ViewRecord>,
        /// Current default shared view.
        default_view: Option<Uuid>,
        /// Current optimistic version.
        views_version: u32,
    },
    /// Git could not read or store the authoritative record.
    #[error("Git: {0}")]
    Git(#[from] CheckpointError),
    /// PostgreSQL could not read or mirror the record.
    #[error("database: {0}")]
    Db(#[from] DbError),
}
