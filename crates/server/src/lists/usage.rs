//! List-item bytes counted during a site-usage rebuild.

use std::collections::HashMap;
use std::sync::Arc;

use revisions::{CheckpointError, GitError};
use uuid::Uuid;

use super::ListError;
use crate::AppState;

/// List-item usage that could be read, with lists whose histories could not be read.
pub struct ListUsage {
    /// Site id to bytes of every accepted ordinary item save in its readable lists.
    pub bytes: HashMap<Uuid, i64>,
    /// List id and error for histories omitted from `bytes`.
    pub failed: Vec<(Uuid, String)>,
}

/// Returns each site's bytes from every accepted ordinary list-item save in Git.
///
/// Each list's history is walked once. Bin changes are housekeeping and reserve no quota. A
/// take-back and the save it rejected are likewise excluded, matching the reservation path in
/// `save_item_locked`. One unreadable list is reported in [`ListUsage::failed`] without losing
/// the counts from other lists.
///
/// # Errors
/// Returns a database or task error if the lists cannot be enumerated or the counting task
/// cannot run.
pub async fn list_bytes(state: &AppState) -> Result<ListUsage, ListError> {
    let lists = state.db().list_repair_states().await?;
    let lists = lists
        .into_iter()
        .filter_map(|state| state.row.map(|row| (state.id, row.site)))
        .collect::<Vec<_>>();
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        let mut bytes = HashMap::<Uuid, i64>::new();
        let mut failed = Vec::new();
        for (list, site) in lists {
            let list_bytes = match store.list_usage_bytes(list) {
                Ok(bytes) => bytes,
                Err(error) => {
                    failed.push((list, error.to_string()));
                    continue;
                }
            };
            let list_bytes = match i64::try_from(list_bytes) {
                Ok(bytes) => bytes,
                Err(error) => {
                    failed.push((list, error.to_string()));
                    continue;
                }
            };
            let Some(site_bytes) = bytes
                .get(&site)
                .copied()
                .unwrap_or_default()
                .checked_add(list_bytes)
            else {
                failed.push((
                    list,
                    format!("list-item usage for site {site} exceeds the database byte count"),
                ));
                continue;
            };
            bytes.insert(site, site_bytes);
        }
        Ok::<_, CheckpointError>(ListUsage { bytes, failed })
    })
    .await
    .map_err(|error| CheckpointError::Git(GitError::new(error)))?
    .map_err(ListError::from)
}
