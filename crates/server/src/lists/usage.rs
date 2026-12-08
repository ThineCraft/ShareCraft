//! List-item bytes counted during a site-usage rebuild.

use std::collections::HashMap;
use std::sync::Arc;

use revisions::{CheckpointError, GitError, accepted_item_change};
use uuid::Uuid;

use super::ListError;
use crate::AppState;

/// Returns each site's bytes from every accepted ordinary list-item save in Git.
///
/// Bin changes are housekeeping and reserve no quota. A take-back and the save it rejected are
/// likewise excluded, matching the reservation path in `save_item_locked`.
///
/// # Errors
/// Returns a database, Git, or item-encoding error if the complete count cannot be made.
pub async fn list_bytes(state: &AppState) -> Result<HashMap<Uuid, i64>, ListError> {
    let lists = state.db().list_repair_states().await?;
    let lists = lists
        .into_iter()
        .filter_map(|state| state.row.map(|row| (state.id, row.site)))
        .collect::<Vec<_>>();
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || {
        let mut bytes = HashMap::<Uuid, i64>::new();
        for (list, site) in lists {
            for item in store.read_items(list)? {
                let mut skip_next = false;
                let add = format!("list: add {}", item.id);
                let change = format!("list: change {}", item.id);
                for version in store.item_history(list, item.id, None, usize::MAX)? {
                    if !accepted_item_change(&version, item.id, &mut skip_next)
                        || (version.message != add && version.message != change)
                    {
                        continue;
                    }
                    let record = store
                        .read_item_at(list, item.id, &version.revision)?
                        .ok_or_else(|| CheckpointError::Corrupt {
                            revision: version.revision.clone(),
                            reason: format!("saved list item {} is missing", item.id),
                        })?;
                    let mut stored = serde_json::to_vec_pretty(&record)?;
                    stored.push(b'\n');
                    let stored = i64::try_from(stored.len()).map_err(GitError::new)?;
                    let site_bytes = bytes.entry(site).or_default();
                    *site_bytes = site_bytes.checked_add(stored).ok_or_else(|| {
                        CheckpointError::Git(GitError::new(format!(
                            "list-item usage for site {site} exceeds the database byte count"
                        )))
                    })?;
                }
            }
        }
        Ok::<_, CheckpointError>(bytes)
    })
    .await
    .map_err(|error| CheckpointError::Git(GitError::new(error)))?
    .map_err(ListError::from)
}
