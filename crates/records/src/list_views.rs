//! Personal list views stored outside the Git-authoritative shared list record.

use collab_core::ids::UserId;
use revisions::ViewRecord;
use serde_json::Value;
use uuid::Uuid;

use crate::{Db, DbError, validate_node_name};

const MAX_PERSONAL_VIEWS: i64 = 50;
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
    /// The owner already has fifty personal views for this list.
    #[error("too many personal views")]
    TooMany,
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

    /// Creates or optimistically updates one personal view and returns its version.
    pub async fn save_personal_view(
        &self,
        list: Uuid,
        owner: UserId,
        view: &ViewRecord,
        version: Option<i32>,
    ) -> Result<i32, ViewWriteError> {
        let clean_name = validate_node_name(&view.name).map_err(|_| ViewWriteError::InvalidName)?;
        let mut stored = view.clone();
        stored.name = clean_name.to_owned();
        let body = serde_json::to_value(&stored).map_err(DbError::new)?;

        if let Some(version) = version {
            let next: Option<i32> = sqlx::query_scalar(
                "update list_personal_views \
                 set name = $5, body = $6, version = version + 1, updated_at = now() \
                 where id = $1 and list_id = $2 and owner = $3 and version = $4 \
                 returning version",
            )
            .bind(view.id)
            .bind(list)
            .bind(owner.0)
            .bind(version)
            .bind(clean_name)
            .bind(body)
            .fetch_optional(self.pool())
            .await
            .map_err(write_error)?;
            if let Some(next) = next {
                return Ok(next);
            }
            let current: Option<i32> = sqlx::query_scalar(
                "select version from list_personal_views \
                 where id = $1 and list_id = $2 and owner = $3",
            )
            .bind(view.id)
            .bind(list)
            .bind(owner.0)
            .fetch_optional(self.pool())
            .await
            .map_err(DbError::from)?;
            return current.map_or_else(
                || Err(ViewWriteError::NotFound),
                |current| Err(ViewWriteError::Changed(current)),
            );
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
        let count: i64 = sqlx::query_scalar(
            "select count(*) from list_personal_views where list_id = $1 and owner = $2",
        )
        .bind(list)
        .bind(owner.0)
        .fetch_one(&mut *transaction)
        .await
        .map_err(DbError::from)?;
        if count >= MAX_PERSONAL_VIEWS {
            return Err(ViewWriteError::TooMany);
        }
        let version: i32 = sqlx::query_scalar(
            "insert into list_personal_views (id, list_id, owner, name, body) \
             values ($1, $2, $3, $4, $5) returning version",
        )
        .bind(view.id)
        .bind(list)
        .bind(owner.0)
        .bind(clean_name)
        .bind(body)
        .fetch_one(&mut *transaction)
        .await
        .map_err(write_error)?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(version)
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

    /// Detaches personal views made from a shared view that has been deleted.
    pub async fn clear_personal_view_parent(
        &self,
        list: Uuid,
        parent: Uuid,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update list_personal_views \
             set body = jsonb_set(body, '{parent}', 'null'::jsonb), \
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
