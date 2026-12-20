//! Copying a replaced column into its replacement while people keep reading and saving.
//!
//! A migration passes through five states, one step at a time (a step is one batch, one index,
//! one switch or one drop), and may be taken up again at any step after a restart:
//!
//! 1. `copying`: rows are read in id order, `COPY_BATCH` at a time after the migration's
//!    `last_id`, converted by the rule, and written back by version (see
//!    [`records::Db::write_migration_batch`]). A save in the meantime writes the old column and
//!    the converted value into the new column (`RowSet::dual`), so the copy skips what it finds
//!    saved since. Values that do not convert are flagged `unconverted`.
//! 2. `indexing`: the new column's index, when its use asks for one.
//! 3. `switching`: one transaction replaces the old column's map row by the new column's and
//!    raises the list's structure generation, so every server serves the new column.
//! 4. `dropping`: the old physical column is dropped; a lock held on the table by someone else
//!    leaves the migration here until the next tick.
//! 5. `done`, with the event `list.migration.finished`.
//!
//! A `rule` migration (required or unique turned on for a column that holds items) uses only
//! `copying`, `indexing` and `done`: `copying` scans the column in id order, `COPY_BATCH` rows at
//! a time, and flags the items that break the rule (see [`records::Db::flag_rule_batch`]);
//! `indexing` builds a unique rule's index over the rows left unflagged. If two items came to
//! share a value meanwhile, the index is refused and the scan starts again.
//!
//! Any other error stops the migration as `failed` (event `list.migration.failed`); saves stop
//! writing the new column and the list keeps being served with the old one.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use collab_core::ids::NodeId;
use records::{
    ActiveMigration, BatchRow, BatchValue, DbError, JobListState, MigrationState, NewEvent,
    NextJobList, RowScope, RuleKind, SourceRow, SqlValue, pg_type,
};
use revisions::ColumnKind;
use serde_json::{Value, json};
use table_core::convert::{ConvertRule, Converted, convert};
use tokio::sync::Notify;
use uuid::Uuid;

use super::values::sql_value;
use super::{ListError, ResolvedType};
use crate::AppState;

/// Rows converted and written in one batch, each batch its own transaction.
pub const COPY_BATCH: usize = 2_000;
/// The pause between two batches, so a copy does not starve what else the database is doing.
pub const COPY_PAUSE: Duration = Duration::from_millis(50);
/// The error a migration is stopped with when the type no longer wants its columns.
pub const ABANDONED: &str = "abandoned";
/// How long one migration (or one list's settle step) may be put off with no progress in
/// between before it stops as failed. By time, not by passes: a pass repeats every 50 ms while
/// another migration works (Ruling 54).
pub const RETRY_WINDOW: Duration = Duration::from_secs(150);
/// The error a migration is stopped with when it was put off for [`RETRY_WINDOW`] with no
/// progress. A reason code only; the retry on the types page starts it again.
pub const RETRIES_EXHAUSTED: &str = "retries_exhausted";

/// When each migration (or list, for the settle step) was first put off since it last made
/// progress, kept for this run of the server (a restart counts afresh).
static PUT_OFF: std::sync::Mutex<Option<HashMap<Uuid, std::time::Instant>>> =
    std::sync::Mutex::new(None);

/// The time now, moved on by the test clock when the settings carry one.
fn now(state: &AppState) -> std::time::Instant {
    let skew = state
        .config()
        .list_migration
        .retry_clock
        .as_ref()
        .map_or(0, |clock| clock.load(std::sync::atomic::Ordering::SeqCst));
    std::time::Instant::now() + Duration::from_millis(skew)
}

/// Records that `id` was put off now (the first time since progress) and returns how long it has
/// been put off.
fn put_off(state: &AppState, id: Uuid) -> Duration {
    let at = now(state);
    let mut guard = PUT_OFF
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let first = *guard
        .get_or_insert_with(HashMap::new)
        .entry(id)
        .or_insert(at);
    at.saturating_duration_since(first)
}

/// Forgets that `id` was put off: it made progress, ended or failed.
fn progressed(id: Uuid) {
    let mut guard = PUT_OFF
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(map) = guard.as_mut() {
        map.remove(&id);
    }
}

/// The most work one worker tick does before leaving the rest to the next tick.
const WORK_PER_TICK: Duration = Duration::from_secs(30);
/// How many times a batch reads again and writes again the rows that changed under it.
const RECOPY_ROUNDS: usize = 3;
/// How many migrations one pass looks at.
const MIGRATIONS_PER_PASS: i64 = 10;

/// A test hook: holds the first batch of a copy after its rows are read, before they are
/// written, until the test lets it go. Settings carry `None` in production.
#[derive(Debug)]
pub struct CopyPause {
    armed: AtomicBool,
    reached: Notify,
    proceed: Notify,
}

impl CopyPause {
    /// A hook that holds the next batch read.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(true),
            reached: Notify::new(),
            proceed: Notify::new(),
        })
    }

    /// Waits until a batch has been read and is being held.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Lets the held batch go on to be written.
    pub fn release(&self) {
        self.proceed.notify_one();
    }

    async fn hold(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.proceed.notified().await;
        }
    }
}

/// Whether the rule has both a kind to read and a kind to write.
#[must_use]
pub(crate) fn copyable(rule: &ConvertRule) -> bool {
    rule.from_kind().is_some() && rule.to_kind().is_some()
}

/// Whether a column of this kind keeps shown text in a column beside its value.
pub(crate) fn has_shown(kind: &ColumnKind) -> bool {
    matches!(kind, ColumnKind::Person { .. } | ColumnKind::Lookup { .. })
}

/// A stored value in the JSON form the conversions read: a person as `{id, name}` (several as an
/// array of them) and a lookup as `{id, list, shown}`, made from the value column and the shown
/// text beside it. Other kinds are as stored.
pub(crate) fn source_json(
    kind: &ColumnKind,
    value: Option<Value>,
    shown: Option<String>,
) -> Option<Value> {
    let value = value?;
    Some(match kind {
        ColumnKind::Person {
            multiple: false, ..
        } => json!({ "id": value, "name": shown.unwrap_or_default() }),
        ColumnKind::Person { multiple: true, .. } => {
            let names: Vec<String> = shown
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();
            Value::Array(
                value
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .map(|(index, id)| {
                        json!({ "id": id, "name": names.get(index).cloned().unwrap_or_default() })
                    })
                    .collect(),
            )
        }
        ColumnKind::Lookup { list, .. } => {
            json!({ "id": value, "list": list, "shown": shown.unwrap_or_default() })
        }
        _ => value,
    })
}

/// Converts rows read from the old column into what the batch writes.
fn batch_rows(
    rule: &ConvertRule,
    from: &ColumnKind,
    to: &ColumnKind,
    read: Vec<SourceRow>,
) -> Result<Vec<BatchRow>, Trouble> {
    let with_shown = has_shown(to);
    let mut rows = Vec::with_capacity(read.len());
    for row in read {
        let mut shown = None;
        let value = match source_json(from, row.value, row.shown) {
            None => BatchValue::Empty,
            Some(old) => match convert(rule, &old) {
                Converted::Empty => BatchValue::Empty,
                Converted::Value(converted) => {
                    let (stored, text) = sql_value(to, &converted)?;
                    if let Some(SqlValue::Text(text)) = text {
                        shown = Some(text);
                    }
                    BatchValue::Value(stored)
                }
                Converted::Unconvertible => BatchValue::Unconvertible { old },
            },
        };
        rows.push(BatchRow {
            id: row.id,
            version: row.version,
            value,
            shown,
            with_shown,
        });
    }
    Ok(rows)
}

/// Why a step did not complete.
enum Trouble {
    /// A lock was not to be had in time; the step is tried again at the next tick.
    Retry,
    /// The migration stops, with this error.
    Failed(String),
}

impl From<DbError> for Trouble {
    fn from(error: DbError) -> Self {
        if error.is_transient() {
            Self::Retry
        } else {
            Self::Failed(error.to_string())
        }
    }
}

impl From<ListError> for Trouble {
    fn from(error: ListError) -> Self {
        match error {
            ListError::Db(error) => error.into(),
            other => Self::Failed(other.to_string()),
        }
    }
}

/// Takes the next step of every column migration that has one, and says whether any did work.
///
/// The worker calls it each tick and again at once while it returns true.
///
/// # Errors
/// Returns the database error that stopped the pass; a migration's own failure is recorded on
/// the migration and is not an error here.
pub async fn advance(state: &AppState) -> Result<bool, ListError> {
    let mut worked = false;
    sweep_failed_indexes(state).await;
    for migration in state.db().runnable_migrations(MIGRATIONS_PER_PASS).await? {
        worked |= step_once(state, &migration).await?.1;
    }
    worked |= advance_jobs(state).await?;
    Ok(worked)
}

/// Moves the type updates' jobs on: a running list whose migrations have all ended is done (or
/// failed, if one of them failed), and each job with nothing running claims its next waiting list
/// and plans its structure, which starts the conversions and rule scans held back until its turn.
///
/// A list left `running` by a crash is settled the same way: its structure is planned again,
/// which starts what the crash cut off.
async fn advance_jobs(state: &AppState) -> Result<bool, ListError> {
    let db = state.db();
    let mut worked = false;
    for running in db.running_job_lists().await? {
        worked |= settle_job_list(state, running).await?;
    }
    while let Some(next) = db.claim_next_job_list().await? {
        worked = true;
        if let Err(error) = super::tables::apply_structure(state, next.list).await {
            eprintln!(
                "sharecraft-server: the structure of list {} could not be planned for its turn: \
                 {error}",
                next.list
            );
        }
    }
    Ok(worked)
}

/// Ends the turn of a running job list when nothing of it is left to run. Returns whether it
/// changed anything.
async fn settle_job_list(state: &AppState, running: NextJobList) -> Result<bool, ListError> {
    let db = state.db();
    let (job, list) = (running.job, running.list);
    let ended = |migrations: &[(MigrationState, Option<String>)]| {
        migrations
            .iter()
            .all(|(state, _)| matches!(state, MigrationState::Done | MigrationState::Failed))
    };
    let migrations = db.job_list_migrations(job, list).await?;
    if !ended(&migrations) {
        progressed(list);
        return Ok(false);
    }
    if let Some((_, error)) = migrations
        .iter()
        .find(|(state, _)| *state == MigrationState::Failed)
    {
        let error = error.as_deref().unwrap_or("the migration failed");
        progressed(list);
        db.set_job_list_state(job, list, JobListState::Failed, Some(error))
            .await?;
        return Ok(true);
    }
    // Nothing runs. A conversion may still be waiting to start (the list was just claimed, a
    // lock timed out, or an earlier conversion of the same column has just switched).
    if let Err(error) = super::tables::apply_structure(state, list).await {
        eprintln!("sharecraft-server: the structure of list {list} could not be planned: {error}");
    }
    let after = db.job_list_migrations(job, list).await?;
    if after.len() != migrations.len() {
        progressed(list);
        return Ok(true);
    }
    if unreadable(state, list) || super::tables::starts_pending(state, list).await? {
        // What is left to start cannot start (a refill that keeps failing, say). Put off for
        // the retry window with no progress, the list fails, so the job goes on to the next.
        if put_off(state, list) >= state.config().list_migration.retry_window {
            progressed(list);
            db.set_job_list_state(job, list, JobListState::Failed, Some(RETRIES_EXHAUSTED))
                .await?;
            return Ok(true);
        }
        return Ok(false);
    }
    progressed(list);
    db.set_job_list_state(job, list, JobListState::Done, None)
        .await?;
    Ok(true)
}

/// Takes one step of one migration (a batch, an index, the switch or the drop) and returns the
/// state it is in afterwards. Another process holding the migration leaves it as it is.
///
/// # Errors
/// Returns the database error that stopped the step; a migration's own failure is recorded on
/// the migration and the state returned is `failed`.
pub async fn step(
    state: &AppState,
    migration: &ActiveMigration,
) -> Result<MigrationState, ListError> {
    Ok(step_once(state, migration).await?.0)
}

/// The state after one step, and whether the step did anything.
async fn step_once(
    state: &AppState,
    listed: &ActiveMigration,
) -> Result<(MigrationState, bool), ListError> {
    let db = state.db();
    let Some(_claim) = db.try_migration_lock(listed.id).await? else {
        return Ok((listed.state, false));
    };
    // Read under the claim: another tick may have moved it on since it was listed.
    let Some(migration) = db.migration(listed.id).await? else {
        return Ok((listed.state, false));
    };
    let outcome = match migration.state {
        MigrationState::Done | MigrationState::Failed => return Ok((migration.state, false)),
        _ if migration.kind == "rule" => rule_step(state, &migration).await,
        _ if migration.kind == "group" => flip_step(state, &migration).await,
        MigrationState::Copying | MigrationState::Indexing | MigrationState::Switching => {
            before_switch(state, &migration).await
        }
        MigrationState::Dropping => drop_old(state, &migration).await,
    };
    match outcome {
        Ok(worked) => {
            progressed(migration.id);
            let after = db.migration(migration.id).await?;
            Ok((after.map_or(migration.state, |after| after.state), worked))
        }
        Err(Trouble::Retry) => {
            // A migration that is dropping has switched: its data is where it is going, and only
            // the old column is left to drop. It keeps trying (D208, Ruling 55), whatever holds
            // the table, and is never failed by the window.
            if migration.state != MigrationState::Dropping
                && put_off(state, migration.id) >= state.config().list_migration.retry_window
            {
                // A lasting trouble: stop, so the job moves on and Retry can start it again.
                progressed(migration.id);
                fail(state, &migration, RETRIES_EXHAUSTED).await?;
                return Ok((MigrationState::Failed, true));
            }
            // Behind the migrations that did not have to wait.
            db.touch_migration(migration.id).await?;
            Ok((migration.state, false))
        }
        Err(Trouble::Failed(error)) => {
            progressed(migration.id);
            fail(state, &migration, &error).await?;
            Ok((MigrationState::Failed, true))
        }
    }
}

/// The test hook that makes a list's type read as unreadable, and so its work wait.
fn unreadable(state: &AppState, list: Uuid) -> bool {
    state
        .config()
        .list_migration
        .unreadable_list
        .as_ref()
        .is_some_and(|hook| {
            *hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                == Some(list)
        })
}

/// The type of the migration's list.
async fn list_type(
    state: &AppState,
    migration: &ActiveMigration,
) -> Result<Arc<ResolvedType>, Trouble> {
    let db = state.db();
    let row = db
        .list(migration.list_id)
        .await?
        .ok_or_else(|| Trouble::Failed("the list is gone".into()))?;
    if unreadable(state, migration.list_id) {
        return Err(Trouble::Retry);
    }
    match state
        .lists_cache()
        .resolved(db, Arc::clone(state.checkpointer()), row.content_type)
        .await
    {
        Ok(resolved) => Ok(resolved),
        // A broken or unreadable type is not this migration's fault: wait for it to be mended.
        Err(ListError::Structure(_) | ListError::TypeBroken | ListError::Git(_)) => {
            Err(Trouble::Retry)
        }
        Err(error) => Err(error.into()),
    }
}

/// One step of a rule migration: a batch of the scan that flags the items breaking the rule, or
/// (for a unique rule, once every item is looked at) the unique index.
///
/// A rule the type no longer asks of the column stops the migration, as `abandoned`.
async fn rule_step(state: &AppState, migration: &ActiveMigration) -> Result<bool, Trouble> {
    let db = state.db();
    let Some(rule) = migration.rule_kind() else {
        return Err(Trouble::Failed(
            "the migration's rule cannot be read".into(),
        ));
    };
    let resolved = list_type(state, migration).await?;
    let wanted = resolved
        .field(migration.new_id)
        .is_some_and(|(field, _)| match rule {
            RuleKind::Required => field.uses.required,
            RuleKind::Unique => field.uses.unique,
        });
    if !wanted {
        // Stopped, with the flags it made taken off the items: the rule is not asked of the
        // column any more (or the column has left the type).
        let row = db
            .list(migration.list_id)
            .await?
            .ok_or_else(|| Trouble::Failed("the list is gone".into()))?;
        db.clear_rule(
            migration.list_id,
            row.table_no,
            migration.new_id,
            rule,
            10_000,
        )
        .await
        .map_err(DbError::from)?;
        announce(state, migration, MigrationState::Failed).await?;
        return Ok(true);
    }
    match migration.state {
        MigrationState::Copying => {
            let limit =
                i64::try_from(state.config().list_migration.copy_batch.max(1)).unwrap_or(i64::MAX);
            if db.flag_rule_batch(migration, rule, limit).await?.scanned > 0 {
                return Ok(true);
            }
            if rule == RuleKind::Unique {
                db.set_migration_state(migration.id, MigrationState::Indexing, None)
                    .await?;
            } else {
                finish_rule(state, migration).await?;
            }
            Ok(true)
        }
        MigrationState::Indexing => {
            if db.create_rule_index(migration).await? {
                finish_rule(state, migration).await?;
            } else {
                // Two items came to have the same value after the scan passed them: look again.
                db.restart_rule_scan(migration.id).await?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// One step of a group flip (see `records::list_migrations::flips`): a batch of the copy, the
/// switch, or the drop of the old places.
///
/// A flip the type no longer asks of the group (it was changed back, or the group was taken out)
/// is given up before its switch, as `abandoned`.
async fn flip_step(state: &AppState, migration: &ActiveMigration) -> Result<bool, Trouble> {
    let db = state.db();
    let Some(spec) = migration.flip() else {
        return Err(Trouble::Failed(
            "the migration's flip cannot be read".into(),
        ));
    };
    if migration.state == MigrationState::Dropping {
        db.drop_group_flip_old(migration).await?;
        db.set_migration_state(migration.id, MigrationState::Done, None)
            .await?;
        announce(state, migration, MigrationState::Done).await?;
        return Ok(true);
    }
    let row = db
        .list(migration.list_id)
        .await?
        .ok_or_else(|| Trouble::Failed("the list is gone".into()))?;
    let wanted = match super::schema::resolved(state, row.content_type).await {
        Ok(asked) if spec.moved => {
            // Every field is where the move takes it: in the group, or out of it.
            let place = spec.to_repeating.then_some(migration.old_id);
            asked
                .group(migration.old_id)
                .is_some_and(|group| group.repeating)
                && spec
                    .fields
                    .iter()
                    .all(|field| place_of(&asked.root, field.column, None) == Some(place))
        }
        Ok(asked) => asked
            .group(migration.old_id)
            .is_some_and(|group| group.repeating == spec.to_repeating),
        // A broken or unreadable type is not this migration's fault: wait for it to be mended.
        Err(ListError::Structure(_) | ListError::TypeBroken | ListError::Git(_)) => {
            return Err(Trouble::Retry);
        }
        Err(error) => return Err(error.into()),
    };
    if !wanted {
        if db.abandon_group_flip(migration).await? {
            announce(state, migration, MigrationState::Failed).await?;
        }
        return Ok(true);
    }
    match migration.state {
        MigrationState::Copying => copy_flip(state, migration).await,
        MigrationState::Indexing => {
            db.set_migration_state(migration.id, MigrationState::Switching, None)
                .await?;
            Ok(true)
        }
        MigrationState::Switching => {
            let switched = db
                .with_list_structure_lock(migration.list_id, |_| async {
                    db.switch_group_flip(migration).await
                })
                .await?;
            // Another structure run holds the list: the next tick tries again.
            let Some(switched) = switched else {
                return Err(Trouble::Retry);
            };
            if switched? {
                state.lists_cache().invalidate_list(migration.list_id).await;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The place a field is stored in: the repeating group around it, `None` for the item table. The
/// answer is `None` when the group has no such field.
fn place_of(
    group: &table_core::ResolvedGroup,
    column: Uuid,
    place: Option<Uuid>,
) -> Option<Option<Uuid>> {
    if group.fields.iter().any(|field| field.column.id == column) {
        return Some(place);
    }
    group.groups.iter().find_map(|child| {
        place_of(
            child,
            column,
            if child.repeating {
                Some(child.id)
            } else {
                place
            },
        )
    })
}

/// One batch of a group flip: read the rows' ids and versions after `last_id`, write what each row
/// holds into the group's new place. An empty read ends the copy.
async fn copy_flip(state: &AppState, migration: &ActiveMigration) -> Result<bool, Trouble> {
    let db = state.db();
    let resolved = list_type(state, migration).await?;
    // The group as the list is served now: its fields' kinds say how an extra entry is shown. A
    // move names the kinds of the moved fields instead.
    let mut kinds: HashMap<Uuid, ColumnKind> = resolved
        .group(migration.old_id)
        .map(|group| {
            group
                .fields
                .iter()
                .map(|field| (field.column.id, field.column.kind.clone()))
                .collect()
        })
        .unwrap_or_default();
    for field in migration.flip().iter().flat_map(|spec| &spec.fields) {
        if let Some((known, _)) = resolved.field(field.column) {
            kinds.insert(field.column, known.column.kind.clone());
        }
    }
    let describe = |column: Uuid, value: Option<Value>, shown: Option<String>| -> Value {
        match kinds.get(&column) {
            Some(kind) => source_json(kind, value, shown).unwrap_or(Value::Null),
            None => value.unwrap_or(Value::Null),
        }
    };
    let settings = &state.config().list_migration;
    let limit = i64::try_from(settings.copy_batch.max(1)).unwrap_or(i64::MAX);
    let batch = db
        .flip_rows(migration, RowScope::After(migration.last_id), limit)
        .await?;
    if batch.is_empty() {
        db.set_migration_state(migration.id, MigrationState::Switching, None)
            .await?;
        return Ok(true);
    }
    if let Some(pause) = &settings.after_read {
        pause.hold().await;
    }
    let mut skipped = db
        .write_flip_rows(migration, &batch, true, &describe)
        .await?
        .skipped_ids;
    // A row saved since it was read wrote both places itself; one binned or restored needs
    // reading again. A row that keeps changing is left to the saves that change it.
    for _ in 0..RECOPY_ROUNDS {
        if skipped.is_empty() {
            break;
        }
        let again = db
            .flip_rows(
                migration,
                RowScope::Ids(&skipped),
                i64::try_from(skipped.len()).unwrap_or(i64::MAX),
            )
            .await?;
        skipped = db
            .write_flip_rows(migration, &again, false, &describe)
            .await?
            .skipped_ids;
    }
    Ok(true)
}

/// Ends a rule migration: the rule is applied. The list's structure is planned again, because
/// the column's other rule may have been waiting for this one.
async fn finish_rule(state: &AppState, migration: &ActiveMigration) -> Result<(), Trouble> {
    state
        .db()
        .set_migration_state(migration.id, MigrationState::Done, None)
        .await?;
    announce(state, migration, MigrationState::Done).await?;
    if let Err(error) = super::tables::apply_structure(state, migration.list_id).await {
        eprintln!(
            "sharecraft-server: the structure of list {} was not planned after its rule: {error}",
            migration.list_id
        );
    }
    Ok(())
}

/// The steps before the switch. They need the type, to know what the new column's use asks for.
async fn before_switch(state: &AppState, migration: &ActiveMigration) -> Result<bool, Trouble> {
    let db = state.db();
    let resolved = list_type(state, migration).await?;
    if abandoned(&resolved, migration) {
        if db.abandon_migration(migration).await? {
            announce(state, migration, MigrationState::Failed).await?;
        }
        return Ok(true);
    }
    match migration.state {
        MigrationState::Copying => copy(state, migration, &resolved).await,
        MigrationState::Indexing => index(state, migration, &resolved).await,
        MigrationState::Switching => switch(state, migration, &resolved).await,
        _ => Ok(false),
    }
}

/// Whether the type has dropped both columns of the migration, and every column that replaced
/// the new one since.
fn abandoned(resolved: &ResolvedType, migration: &ActiveMigration) -> bool {
    let mut reach = vec![migration.old_id, migration.new_id];
    loop {
        let before = reach.len();
        for replacement in &resolved.replaced {
            if reach.contains(&replacement.old) && !reach.contains(&replacement.new) {
                reach.push(replacement.new);
            }
        }
        if reach.len() == before {
            break;
        }
    }
    !reach.iter().any(|column| resolved.field(*column).is_some())
}

fn rule_of(migration: &ActiveMigration) -> Result<ConvertRule, Trouble> {
    serde_json::from_value(migration.rule.clone())
        .map_err(|_| Trouble::Failed("the migration's rule cannot be read".into()))
}

/// One batch: read after `last_id`, convert, write. An empty read ends the copy.
async fn copy(
    state: &AppState,
    migration: &ActiveMigration,
    resolved: &ResolvedType,
) -> Result<bool, Trouble> {
    let db = state.db();
    let rule = rule_of(migration)?;
    if !copyable(&rule) {
        return Err(Trouble::Failed(
            "the migration's rule does not say what to read and what to write".into(),
        ));
    }
    let (Some(from), Some(to)) = (rule.from_kind(), rule.to_kind()) else {
        return Err(Trouble::Failed("the migration's rule has no kinds".into()));
    };
    let settings = &state.config().list_migration;
    let limit = i64::try_from(settings.copy_batch.max(1)).unwrap_or(i64::MAX);
    let batch = db
        .read_migration_rows(
            migration,
            RowScope::After(migration.last_id),
            limit,
            has_shown(from),
        )
        .await?;
    if batch.is_empty() {
        let next = if wants_index(resolved, migration) {
            MigrationState::Indexing
        } else {
            MigrationState::Switching
        };
        db.set_migration_state(migration.id, next, None).await?;
        return Ok(true);
    }
    if let Some(pause) = &settings.after_read {
        pause.hold().await;
    }
    let rows = batch_rows(&rule, from, to, batch)?;
    let mut skipped = db
        .write_migration_batch(migration, &rows)
        .await?
        .skipped_ids;
    // A row changed since it was read and not by a save (a save wrote both columns): binned or
    // restored. Read it again and write it again, a few times; one that keeps changing is left
    // to the saves that change it, which write both columns.
    for _ in 0..RECOPY_ROUNDS {
        if skipped.is_empty() {
            break;
        }
        let again = db
            .read_migration_rows(
                migration,
                RowScope::Ids(&skipped),
                i64::try_from(skipped.len()).unwrap_or(i64::MAX),
                has_shown(from),
            )
            .await?;
        let rows = batch_rows(&rule, from, to, again)?;
        skipped = db
            .rewrite_migration_rows(migration, &rows)
            .await?
            .skipped_ids;
    }
    Ok(true)
}

/// Whether the new column's use asks for an index, and so whether the migration indexes it.
fn wants_index(resolved: &ResolvedType, migration: &ActiveMigration) -> bool {
    resolved
        .field(migration.new_id)
        .is_some_and(|(field, _)| field.uses.indexed || field.uses.unique)
}

async fn index(
    state: &AppState,
    migration: &ActiveMigration,
    resolved: &ResolvedType,
) -> Result<bool, Trouble> {
    let db = state.db();
    if let Some((field, _)) = resolved.field(migration.new_id)
        && (field.uses.indexed || field.uses.unique)
    {
        db.create_migration_index(migration, field.uses.unique)
            .await?;
    }
    db.set_migration_state(migration.id, MigrationState::Switching, None)
        .await?;
    Ok(true)
}

/// The switch, with the list's structure lock held so a structure run cannot plan across it.
async fn switch(
    state: &AppState,
    migration: &ActiveMigration,
    resolved: &ResolvedType,
) -> Result<bool, Trouble> {
    let db = state.db();
    let (field, _) = resolved
        .field(migration.new_id)
        .ok_or_else(|| Trouble::Failed("the new column is not in the type".into()))?;
    let (data_type, _) = pg_type(&field.column.kind);
    let switched = db
        .with_list_structure_lock(migration.list_id, |_| async {
            db.switch_migration(migration, data_type).await
        })
        .await?;
    // Another structure run holds the list: the next tick tries again.
    let Some(switched) = switched else {
        return Err(Trouble::Retry);
    };
    if switched? {
        state.lists_cache().invalidate_list(migration.list_id).await;
    }
    Ok(true)
}

/// Drops the old physical column, and finishes.
async fn drop_old(state: &AppState, migration: &ActiveMigration) -> Result<bool, Trouble> {
    let db = state.db();
    db.drop_migration_column(migration).await?;
    // The old column is gone, and with it any flag an item had for it (a required or unique
    // rule it had; the flags of its replacement stay).
    let row = db
        .list(migration.list_id)
        .await?
        .ok_or_else(|| Trouble::Failed("the list is gone".into()))?;
    db.clear_column_flags(migration.list_id, row.table_no, migration.old_id)
        .await
        .map_err(DbError::from)?;
    db.set_migration_state(migration.id, MigrationState::Done, None)
        .await?;
    announce(state, migration, MigrationState::Done).await?;
    Ok(true)
}

/// Stops a migration with `error`.
async fn fail(state: &AppState, migration: &ActiveMigration, error: &str) -> Result<(), ListError> {
    let db = state.db();
    let Some(current) = db.migration(migration.id).await? else {
        return Ok(());
    };
    if matches!(current.state, MigrationState::Done | MigrationState::Failed) {
        return Ok(());
    }
    db.set_migration_state(migration.id, MigrationState::Failed, Some(error))
        .await?;
    announce(state, migration, MigrationState::Failed).await?;
    // Nothing the migration made stays behind when it will never switch: the index of the new
    // column, or a group flip's new table or columns. This is best effort and comes after the
    // announcement: one that cannot be dropped now (a lock held on the table) is left for
    // `sweep_failed_indexes` on a later tick. A rule migration makes nothing: the indexes on its
    // column are the column's own and stay.
    if current.state != MigrationState::Dropping {
        let dropped = match migration.kind.as_str() {
            "rule" => Ok(()),
            // A group flip that never switched leaves its new table or columns behind.
            "group" => db.drop_group_flip_new(migration).await,
            _ => db.drop_migration_index(migration).await,
        };
        if let Err(error) = dropped {
            eprintln!(
                "sharecraft-server: what failed list migration {} made stays for now: {error}",
                migration.id
            );
        }
    }
    Ok(())
}

/// Drops what failed migrations that never switched left behind: indexes on a new column, and a
/// failed group flip's new table or columns.
async fn sweep_failed_indexes(state: &AppState) {
    let db = state.db();
    match db.failed_flips_with_leftovers().await {
        Ok(left) => {
            for migration in left {
                if let Err(error) = db.drop_group_flip_new(&migration).await {
                    eprintln!(
                        "sharecraft-server: what failed group flip {} made stays for now: {error}",
                        migration.id
                    );
                }
            }
        }
        Err(error) => eprintln!("sharecraft-server: group flip sweep failed: {error}"),
    }
    let left = match db.failed_migrations_with_index().await {
        Ok(left) => left,
        Err(error) => {
            eprintln!("sharecraft-server: list migration index sweep failed: {error}");
            return;
        }
    };
    for migration in left {
        if let Err(error) = db.drop_migration_index(&migration).await {
            eprintln!(
                "sharecraft-server: the index of failed list migration {} stays for now: {error}",
                migration.id
            );
        }
    }
}

/// Makes every server serve the list as it is now, and records that the migration ended. The
/// event names ids and counts only.
async fn announce(
    state: &AppState,
    migration: &ActiveMigration,
    ended: MigrationState,
) -> Result<(), ListError> {
    let db = state.db();
    db.bump_structure_generation(migration.list_id).await?;
    state.lists_cache().invalidate_list(migration.list_id).await;
    let list: Uuid = migration.list_id;
    let (kind, detail) = if ended == MigrationState::Done {
        let counts = db
            .migration(migration.id)
            .await?
            .unwrap_or_else(|| migration.clone());
        (
            "list.migration.finished",
            json!({
                "list": list,
                "column": migration.new_id,
                "copied": counts.copied,
                "unconverted": counts.unconverted,
            }),
        )
    } else {
        (
            "list.migration.failed",
            json!({ "list": list, "column": migration.new_id }),
        )
    };
    db.append_event(&NewEvent {
        kind,
        actor: None,
        subject: None,
        document: None,
        node: Some(NodeId(list)),
        detail,
    })
    .await?;
    Ok(())
}

/// One worker tick of migration work: steps one after another, with a short pause between them,
/// for at most thirty seconds.
pub async fn run_cycle(state: &AppState) {
    let started = Instant::now();
    loop {
        match advance(state).await {
            Ok(true) if started.elapsed() < WORK_PER_TICK => {
                tokio::time::sleep(COPY_PAUSE).await;
            }
            Ok(_) => break,
            Err(error) => {
                eprintln!("sharecraft-server: list migration step failed: {error}");
                break;
            }
        }
    }
}
