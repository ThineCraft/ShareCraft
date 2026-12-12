//! Personal list views stored outside the Git-authoritative shared list record.

use collab_core::ids::UserId;
use revisions::ViewRecord;
use serde_json::Value;
use uuid::Uuid;

use crate::tree::MAX_NAME_CHARS;
use crate::{Db, DbError, validate_node_name};

const MAX_PERSONAL_VIEWS: i64 = 50;
/// How often a free name is looked for before giving up, when renames keep taking it.
const MAX_NAME_ATTEMPTS: usize = 5;
const UNIQUE_NAME_CONSTRAINT: &str = "list_personal_views_list_id_owner_name_key";

/// Why a personal view could not be saved.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewWriteError {
    /// The personal view being updated does not exist for this owner and list.
    #[error("personal view does not exist")]
    NotFound,
    /// The supplied version was stale; contains the current version.
    #[error("the personal view changed (current version {0})")]
    Changed(i32),
    /// Another personal view for this owner and list has the same name.
    #[error("a personal view already has that name")]
    NameTaken,
    /// The name does not satisfy the content-tree naming rules.
    #[error("invalid personal view name")]
    InvalidName,
    /// The owner already has fifty personal views for this list, not counting automatic copies.
    #[error("too many personal views")]
    TooMany,
    /// The owner already has an automatic copy of this shared view, or of All items.
    #[error("an automatic copy of this view already exists")]
    CopyExists {
        /// The stored copy.
        view: Box<ViewRecord>,
        /// Its current version.
        version: i32,
    },
    /// PostgreSQL failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

fn write_error(error: sqlx::Error) -> ViewWriteError {
    let name_taken = error.as_database_error().is_some_and(|database| {
        database.code().as_deref() == Some("23505")
            && database.constraint() == Some(UNIQUE_NAME_CONSTRAINT)
    });
    if name_taken {
        ViewWriteError::NameTaken
    } else {
        ViewWriteError::Db(error.into())
    }
}

fn with_clean_name(view: &ViewRecord) -> Result<ViewRecord, ViewWriteError> {
    let name = validate_node_name(&view.name).map_err(|_| ViewWriteError::InvalidName)?;
    Ok(ViewRecord {
        name: name.to_owned(),
        ..view.clone()
    })
}

/// `name`, or the first of `name (mine)`, `name (mine 2)` … that `taken` does not hold. Names
/// compare exactly, as the unique constraint compares them, and `name` is shortened by whole
/// characters when the result would pass the name limit.
fn free_copy_name(name: &str, taken: &[String]) -> String {
    let is_free = |candidate: &String| !taken.contains(candidate);
    let mine = |suffix: &str| {
        let room = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
        let stem: String = name.chars().take(room).collect();
        format!("{}{suffix}", stem.trim_end())
    };
    std::iter::once(name.to_owned())
        .chain(std::iter::once_with(|| mine(" (mine)")))
        .chain((2_u64..).map(|number| mine(&format!(" (mine {number})"))))
        .find(is_free)
        .unwrap_or_else(|| name.to_owned())
}

impl Db {
    /// Returns one owner's personal views for a list, newest first.
    pub async fn personal_views(
        &self,
        list: Uuid,
        owner: UserId,
    ) -> Result<Vec<(ViewRecord, i32)>, DbError> {
        let rows: Vec<(Value, i32)> = sqlx::query_as(
            "select body, version from list_personal_views \
             where list_id = $1 and owner = $2 order by updated_at desc, id desc",
        )
        .bind(list)
        .bind(owner.0)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|(body, version)| {
                serde_json::from_value(body)
                    .map(|view| (view, version))
                    .map_err(DbError::new)
            })
            .collect()
    }

    /// Creates one personal view; returns it as stored, with its version.
    ///
    /// A view with `auto` set becomes the owner's one automatic copy of its `parent`, or of All
    /// items without one, under a free name. `base` is stored only on automatic copies.
    ///
    /// # Errors
    /// `CopyExists` when the owner already has that automatic copy; otherwise as each
    /// [`ViewWriteError`] says.
    pub async fn create_personal_view(
        &self,
        list: Uuid,
        owner: UserId,
        view: &ViewRecord,
    ) -> Result<(ViewRecord, i32), ViewWriteError> {
        let stored = with_clean_name(view)?;
        let free_name = stored.auto;
        self.insert_personal_view(list, owner, stored, free_name)
            .await
    }

    /// Creates an ordinary personal view from an automatic copy whose shared view no longer
    /// exists, under a free name; returns it as stored, with its version.
    ///
    /// # Errors
    /// As [`Db::create_personal_view`] for a view the owner makes on purpose, except that a taken
    /// name is replaced.
    pub async fn save_detached_copy(
        &self,
        list: Uuid,
        owner: UserId,
        view: &ViewRecord,
    ) -> Result<(ViewRecord, i32), ViewWriteError> {
        let mut stored = with_clean_name(view)?;
        stored.auto = false;
        stored.parent = None;
        self.insert_personal_view(list, owner, stored, true).await
    }

    /// Updates one personal view if it is still at `version`; returns it as stored, with its new
    /// version.
    ///
    /// The stored `auto` and `parent` are kept, whatever `view` holds, and `base` is stored only
    /// on automatic copies. An automatic copy whose shared view is not among `shared`, the list's
    /// present ones, becomes an ordinary view. The limit on ordinary views applies to creating
    /// them only.
    ///
    /// # Errors
    /// `NotFound`, `Changed`, `NameTaken`, `InvalidName` or `Db`, as each [`ViewWriteError`] says.
    pub async fn update_personal_view(
        &self,
        list: Uuid,
        owner: UserId,
        view: &ViewRecord,
        version: i32,
        shared: &[Uuid],
    ) -> Result<(ViewRecord, i32), ViewWriteError> {
        let mut stored = with_clean_name(view)?;
        let mut transaction = self.pool().begin().await.map_err(DbError::from)?;
        // The row stays locked, so a shared view deleted meanwhile frees this copy either before
        // it is read here or after it is written.
        let current: Option<(Value, i32)> = sqlx::query_as(
            "select body, version from list_personal_views \
             where id = $1 and list_id = $2 and owner = $3 for update",
        )
        .bind(stored.id)
        .bind(list)
        .bind(owner.0)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(DbError::from)?;
        let (current, current_version) = current.ok_or(ViewWriteError::NotFound)?;
        if current_version != version {
            return Err(ViewWriteError::Changed(current_version));
        }
        let current: ViewRecord = serde_json::from_value(current).map_err(DbError::new)?;
        stored.auto = current.auto;
        stored.parent = current.parent;
        if stored.auto
            && stored
                .parent
                .is_some_and(|parent| !shared.contains(&parent))
        {
            stored.auto = false;
            stored.parent = None;
        }
        if !stored.auto {
            stored.base = None;
        }
        let next: i32 = sqlx::query_scalar(
            "update list_personal_views \
             set name = $2, body = $3, version = version + 1, updated_at = now() \
             where id = $1 returning version",
        )
        .bind(stored.id)
        .bind(&stored.name)
        .bind(serde_json::to_value(&stored).map_err(DbError::new)?)
        .fetch_one(&mut *transaction)
        .await
        .map_err(write_error)?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok((stored, next))
    }

    /// Inserts one personal view and returns it as stored. With `free_name` a name already taken
    /// is replaced by a free one; without it, it is refused.
    async fn insert_personal_view(
        &self,
        list: Uuid,
        owner: UserId,
        mut stored: ViewRecord,
        free_name: bool,
    ) -> Result<(ViewRecord, i32), ViewWriteError> {
        if !stored.auto {
            stored.base = None;
        }
        let mut transaction = self.pool().begin().await.map_err(DbError::from)?;
        let list_exists: Option<Uuid> =
            sqlx::query_scalar("select id from lists where id = $1 for update")
                .bind(list)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(DbError::from)?;
        if list_exists.is_none() {
            return Err(ViewWriteError::Db(DbError::new("list does not exist")));
        }
        if stored.auto {
            let copy: Option<(Value, i32)> = sqlx::query_as(
                "select body, version from list_personal_views \
                 where list_id = $1 and owner = $2 and body ->> 'auto' = 'true' \
                   and body ->> 'parent' is not distinct from $3 \
                 limit 1",
            )
            .bind(list)
            .bind(owner.0)
            .bind(stored.parent.map(|parent| parent.to_string()))
            .fetch_optional(&mut *transaction)
            .await
            .map_err(DbError::from)?;
            if let Some((view, version)) = copy {
                let view = serde_json::from_value(view).map_err(DbError::new)?;
                return Err(ViewWriteError::CopyExists { view, version });
            }
        } else {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from list_personal_views \
                 where list_id = $1 and owner = $2 \
                   and body ->> 'auto' is distinct from 'true'",
            )
            .bind(list)
            .bind(owner.0)
            .fetch_one(&mut *transaction)
            .await
            .map_err(DbError::from)?;
            if count >= MAX_PERSONAL_VIEWS {
                return Err(ViewWriteError::TooMany);
            }
        }
        let wanted = stored.name.clone();
        // The list's lock keeps other creates out, but a view can be renamed without it. A name
        // taken that way leaves nothing inserted, and the next attempt sees it.
        let attempts = if free_name { MAX_NAME_ATTEMPTS } else { 1 };
        for _ in 0..attempts {
            if free_name {
                let taken: Vec<String> = sqlx::query_scalar(
                    "select name from list_personal_views where list_id = $1 and owner = $2",
                )
                .bind(list)
                .bind(owner.0)
                .fetch_all(&mut *transaction)
                .await
                .map_err(DbError::from)?;
                stored.name = free_copy_name(&wanted, &taken);
            }
            let version: Option<i32> = sqlx::query_scalar(
                "insert into list_personal_views (id, list_id, owner, name, body) \
                 values ($1, $2, $3, $4, $5) \
                 on conflict (list_id, owner, name) do nothing returning version",
            )
            .bind(stored.id)
            .bind(list)
            .bind(owner.0)
            .bind(&stored.name)
            .bind(serde_json::to_value(&stored).map_err(DbError::new)?)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(DbError::from)?;
            if let Some(version) = version {
                transaction.commit().await.map_err(DbError::from)?;
                return Ok((stored, version));
            }
        }
        Err(ViewWriteError::NameTaken)
    }

    /// Deletes one owner's personal view, returning whether it existed.
    pub async fn delete_personal_view(
        &self,
        list: Uuid,
        owner: UserId,
        view: Uuid,
    ) -> Result<bool, DbError> {
        let result = sqlx::query(
            "delete from list_personal_views where id = $1 and list_id = $2 and owner = $3",
        )
        .bind(view)
        .bind(list)
        .bind(owner.0)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected() != 0)
    }

    /// Detaches personal views made from a shared view that has been deleted. Automatic copies of
    /// it become ordinary personal views, even when that puts their owner over the limit.
    pub async fn clear_personal_view_parent(
        &self,
        list: Uuid,
        parent: Uuid,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update list_personal_views \
             set body = jsonb_set(body - 'auto' - 'base', '{parent}', 'null'::jsonb), \
                 version = version + 1, updated_at = now() \
             where list_id = $1 and body ->> 'parent' = $2",
        )
        .bind(list)
        .bind(parent.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }
}
