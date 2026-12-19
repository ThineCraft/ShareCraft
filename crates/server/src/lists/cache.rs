//! Current list schema, generated mappings, and shared-view records.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use records::{Db, ListMap};
use revisions::{ListRecord, RevisionId};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::schema::SchemaSnapshot;
use super::tables::serving_type;
use super::{ListError, ResolvedType};
use crate::Checkpointer;

struct SchemaEntry {
    tip: Option<RevisionId>,
    broken_columns: Vec<Uuid>,
    broken_types: Vec<Uuid>,
    snapshot: Arc<SchemaSnapshot>,
    resolved: HashMap<Uuid, Arc<ResolvedType>>,
}

#[derive(Default)]
struct MapEntries(HashMap<Uuid, (i64, Arc<ListMap>)>);

struct ServingEntry {
    generation: i64,
    base: Arc<ResolvedType>,
    serving: Arc<ResolvedType>,
}

#[derive(Default)]
struct ServingEntries(HashMap<Uuid, ServingEntry>);

#[derive(Default)]
struct ViewEntries(HashMap<Uuid, (Option<RevisionId>, Arc<ListRecord>)>);

/// Counts cache fills rather than cheap version checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListsCacheStats {
    /// Authoritative schema snapshots read from Git.
    pub schema_reads: u64,
    /// Generated list maps read from PostgreSQL.
    pub map_reads: u64,
    /// List records holding shared views read from Git.
    pub view_reads: u64,
}

/// Version-keyed list data shared by every clone of [`crate::AppState`].
#[derive(Default)]
pub struct ListsCache {
    schema: Mutex<Option<SchemaEntry>>,
    maps: Mutex<MapEntries>,
    serving: Mutex<ServingEntries>,
    views: Mutex<ViewEntries>,
    schema_reads: AtomicU64,
    map_reads: AtomicU64,
    view_reads: AtomicU64,
}

impl ListsCache {
    /// Resolves a type once for each authoritative schema tip.
    pub async fn resolved(
        &self,
        db: &Db,
        store: Arc<dyn Checkpointer>,
        type_id: Uuid,
    ) -> Result<Arc<ResolvedType>, ListError> {
        let tip_store = Arc::clone(&store);
        let tip = tokio::task::spawn_blocking(move || tip_store.schema_tip())
            .await
            .map_err(join_error)??;
        let (mut broken_columns, mut broken_types) = db.schema_reconcile_failures().await?;
        broken_columns.sort_unstable();
        broken_types.sort_unstable();
        let mut cached = self.schema.lock().await;
        if cached.as_ref().is_none_or(|entry| {
            entry.tip != tip
                || entry.broken_columns != broken_columns
                || entry.broken_types != broken_types
        }) {
            let snapshot = Arc::new(SchemaSnapshot::read_from(db, store).await?);
            self.schema_reads.fetch_add(1, Ordering::Relaxed);
            *cached = Some(SchemaEntry {
                tip,
                broken_columns,
                broken_types,
                snapshot,
                resolved: HashMap::new(),
            });
        }
        let Some(entry) = cached.as_mut() else {
            return Err(ListError::Unavailable);
        };
        if let Some(resolved) = entry.resolved.get(&type_id) {
            return Ok(Arc::clone(resolved));
        }
        let resolved = Arc::new(entry.snapshot.resolve(type_id)?);
        entry.resolved.insert(type_id, Arc::clone(&resolved));
        Ok(resolved)
    }

    /// The type a list is served with: its resolved type, except that a replacing column whose
    /// copy has not switched yet shows the column it replaces (see [`serving_type`]).
    ///
    /// Made once for each structure generation and schema tip; a type without replacements is
    /// returned as [`ListsCache::resolved`] has it.
    pub async fn serving(
        &self,
        db: &Db,
        store: Arc<dyn Checkpointer>,
        list: Uuid,
        type_id: Uuid,
    ) -> Result<Arc<ResolvedType>, ListError> {
        let resolved = self.resolved(db, store, type_id).await?;
        if resolved.replaced.is_empty() && resolved.root.groups.is_empty() {
            return Ok(resolved);
        }
        let generation = db.list_structure_generation(list).await?;
        if let Some(entry) = self.serving.lock().await.0.get(&list)
            && entry.generation == generation
            && Arc::ptr_eq(&entry.base, &resolved)
        {
            return Ok(Arc::clone(&entry.serving));
        }
        // Also with nothing active: a replacement whose list waits for its turn in a job has not
        // started, and the list is still served with the column it replaces.
        let active = db.active_migrations(list).await?;
        let serving = {
            let map = self.map(db, list).await?;
            let snapshot = {
                let cached = self.schema.lock().await;
                cached
                    .as_ref()
                    .map(|entry| Arc::clone(&entry.snapshot))
                    .ok_or(ListError::Unavailable)?
            };
            Arc::new(serving_type(&resolved, &map, &active, snapshot.columns()))
        };
        self.serving.lock().await.0.insert(
            list,
            ServingEntry {
                generation,
                base: resolved,
                serving: Arc::clone(&serving),
            },
        );
        Ok(serving)
    }

    /// Reads a generated map once for each list structure generation.
    pub async fn map(&self, db: &Db, list: Uuid) -> Result<Arc<ListMap>, ListError> {
        let generation = db.list_structure_generation(list).await?;
        let mut cached = self.maps.lock().await;
        if let Some((cached_generation, map)) = cached.0.get(&list)
            && *cached_generation == generation
        {
            return Ok(Arc::clone(map));
        }
        let map = Arc::new(db.list_map(list).await?);
        self.map_reads.fetch_add(1, Ordering::Relaxed);
        let generation_after = db.list_structure_generation(list).await?;
        if generation_after == generation && !map.structure_pending {
            cached.0.insert(list, (generation, Arc::clone(&map)));
        }
        Ok(map)
    }

    /// Reads one list record once for each list-ref tip.
    pub async fn list_record(
        &self,
        store: Arc<dyn Checkpointer>,
        list: Uuid,
    ) -> Result<(Option<RevisionId>, Arc<ListRecord>), ListError> {
        let tip_store = Arc::clone(&store);
        let tip = tokio::task::spawn_blocking(move || tip_store.list_tip(list))
            .await
            .map_err(join_error)??;
        let mut cached = self.views.lock().await;
        if let Some((cached_tip, record)) = cached.0.get(&list)
            && *cached_tip == tip
        {
            return Ok((tip, Arc::clone(record)));
        }
        let record = tokio::task::spawn_blocking(move || store.read_list_record(list))
            .await
            .map_err(join_error)??
            .ok_or(records::AccessError::NotFound)?;
        let record = Arc::new(record);
        self.view_reads.fetch_add(1, Ordering::Relaxed);
        cached.0.insert(list, (tip.clone(), Arc::clone(&record)));
        Ok((tip, record))
    }

    /// Drops a list record after a successful shared-view write.
    pub async fn invalidate_views(&self, list: Uuid) {
        self.views.lock().await.0.remove(&list);
    }

    /// Drops every cache entry owned by one list after its purge commits.
    pub async fn invalidate_list(&self, list: Uuid) {
        self.maps.lock().await.0.remove(&list);
        self.serving.lock().await.0.remove(&list);
        self.views.lock().await.0.remove(&list);
    }

    /// Reports whether one list has map and view entries, for integration tests.
    pub async fn entries_for_tests(&self, list: Uuid) -> (bool, bool) {
        let map = self.maps.lock().await.0.contains_key(&list);
        let views = self.views.lock().await.0.contains_key(&list);
        (map, views)
    }

    /// Returns fill counters for integration tests and diagnostics.
    #[must_use]
    pub fn stats(&self) -> ListsCacheStats {
        ListsCacheStats {
            schema_reads: self.schema_reads.load(Ordering::Relaxed),
            map_reads: self.map_reads.load(Ordering::Relaxed),
            view_reads: self.view_reads.load(Ordering::Relaxed),
        }
    }
}

fn join_error(error: tokio::task::JoinError) -> ListError {
    revisions::CheckpointError::Git(revisions::GitError::new(error)).into()
}
