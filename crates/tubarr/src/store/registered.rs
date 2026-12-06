//! Registered videos (`registered_videos`, migration 0041): ids `/play` serves although Tubarr never
//! released them, each with the egresses it resolves through, in order.

use std::path::Path;

use serde::Serialize;
use sqlx::{Sqlite, SqliteConnection, Transaction, types::Json};

use super::{Db, StoreError, unix_now};
use crate::{egress::EgressName, play::table};

/// A registration as written by the admin API or a bulk sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRegistration {
    pub video_id: String,
    /// At least one name, tried in this order.
    pub egress: Vec<EgressName>,
    pub label: Option<String>,
    /// Unix seconds. `None` never expires.
    pub expires_at: Option<i64>,
}

/// A stored registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Registration {
    pub video_id: String,
    pub egress: Vec<EgressName>,
    pub label: Option<String>,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(sqlx::FromRow)]
struct RegistrationRow {
    video_id: String,
    egress: Json<Vec<String>>,
    label: Option<String>,
    expires_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl From<RegistrationRow> for Registration {
    fn from(row: RegistrationRow) -> Self {
        Self {
            video_id: row.video_id,
            egress: parse_names(row.egress.0).collect(),
            label: row.label,
            expires_at: row.expires_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn parse_names(names: Vec<String>) -> impl Iterator<Item = EgressName> {
    names
        .into_iter()
        .filter_map(|name| EgressName::try_from(name).ok())
}

async fn upsert(
    conn: &mut SqliteConnection,
    r: &NewRegistration,
    now: i64,
) -> Result<RegistrationRow, sqlx::Error> {
    let egress: Vec<&str> = r.egress.iter().map(EgressName::as_str).collect();
    sqlx::query_as(
        "INSERT INTO registered_videos (video_id, egress, label, expires_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (video_id) DO UPDATE SET egress = excluded.egress, label = excluded.label,
             expires_at = excluded.expires_at, updated_at = excluded.updated_at
         RETURNING *",
    )
    .bind(&r.video_id)
    .bind(Json(egress))
    .bind(&r.label)
    .bind(r.expires_at)
    .bind(now)
    .bind(now)
    .fetch_one(conn)
    .await
}

/// Evict these files under the write lock held by the registration change. A new release or a
/// table publication can proceed once the removal and the database transaction finish.
async fn remove_unreleased_tables(
    conn: &mut SqliteConnection,
    deleted: Vec<String>,
    index_dir: Option<&Path>,
) -> Result<u64, StoreError> {
    let count = deleted.len() as u64;
    if let Some(dir) = index_dir
        && !deleted.is_empty()
    {
        let ids = sqlx::query_scalar(
            "SELECT d.value FROM json_each(?) AS d
             WHERE NOT EXISTS (SELECT 1 FROM released_videos v WHERE v.video_id = d.value)",
        )
        .bind(Json(deleted))
        .fetch_all(conn)
        .await?;
        table::remove_videos(dir, ids).await;
    }
    Ok(count)
}

impl Db {
    /// Creates or replaces one registration. `created_at` survives a replace.
    pub async fn put_registration(&self, r: &NewRegistration) -> Result<(), StoreError> {
        self.save_registration(r).await?;
        Ok(())
    }

    /// Returns the row as written, even if another request changes it immediately after.
    pub(crate) async fn save_registration(
        &self,
        r: &NewRegistration,
    ) -> Result<Registration, StoreError> {
        let mut conn = self.pool.acquire().await?;
        Ok(upsert(&mut conn, r, unix_now()).await?.into())
    }

    /// `true` when a row was removed.
    pub async fn delete_registration(&self, video_id: &str) -> Result<bool, StoreError> {
        self.delete_registration_at(video_id, None).await
    }

    pub(crate) async fn delete_registration_at(
        &self,
        video_id: &str,
        index_dir: Option<&Path>,
    ) -> Result<bool, StoreError> {
        let (_, deleted) = self
            .apply_registrations_at(&[], &[video_id.to_owned()], index_dir)
            .await?;
        Ok(deleted > 0)
    }

    /// The registration for `video_id`, expired or not.
    pub async fn registration(&self, video_id: &str) -> Result<Option<Registration>, StoreError> {
        let row: Option<RegistrationRow> =
            sqlx::query_as("SELECT * FROM registered_videos WHERE video_id = ?")
                .bind(video_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(Registration::from))
    }

    pub async fn registrations(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Registration>, i64), StoreError> {
        let mut tx = self.pool.begin().await?;
        let rows: Vec<RegistrationRow> =
            sqlx::query_as("SELECT * FROM registered_videos ORDER BY video_id LIMIT ? OFFSET ?")
                .bind(limit)
                .bind(offset)
                .fetch_all(&mut *tx)
                .await?;
        let total = sqlx::query_scalar("SELECT count(*) FROM registered_videos")
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((rows.into_iter().map(Registration::from).collect(), total))
    }

    pub async fn apply_registrations(
        &self,
        put: &[NewRegistration],
        remove: &[String],
    ) -> Result<(u64, u64), StoreError> {
        self.apply_registrations_at(put, remove, None).await
    }

    pub(crate) async fn apply_registrations_at(
        &self,
        put: &[NewRegistration],
        remove: &[String],
        index_dir: Option<&Path>,
    ) -> Result<(u64, u64), StoreError> {
        let mut tx = self.pool.begin().await?;
        let now = unix_now();
        for r in put {
            upsert(&mut tx, r, now).await?;
        }
        let deleted = if remove.is_empty() {
            0
        } else {
            let deleted = sqlx::query_scalar(
                "DELETE FROM registered_videos
                 WHERE video_id IN (SELECT value FROM json_each(?))
                 RETURNING video_id",
            )
            .bind(Json(remove))
            .fetch_all(&mut *tx)
            .await?;
            remove_unreleased_tables(&mut tx, deleted, index_dir).await?
        };
        tx.commit().await?;
        Ok((put.len() as u64, deleted))
    }

    pub async fn prune_registrations(&self, now: i64) -> Result<u64, StoreError> {
        self.prune_registrations_at(now, None).await
    }

    pub(crate) async fn prune_registrations_at(
        &self,
        now: i64,
        index_dir: Option<&Path>,
    ) -> Result<u64, StoreError> {
        let mut tx = self.pool.begin().await?;
        let deleted = sqlx::query_scalar(
            "DELETE FROM registered_videos
             WHERE expires_at IS NOT NULL AND expires_at <= ?
             RETURNING video_id",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        let count = remove_unreleased_tables(&mut tx, deleted, index_dir).await?;
        tx.commit().await?;
        Ok(count)
    }

    /// Legacy sample tables are evidence of a release only for ids without a registration row.
    pub(crate) async fn remember_legacy_sample_tables(
        &self,
        ids: &[String],
    ) -> Result<u64, StoreError> {
        Ok(sqlx::query(
            "INSERT OR IGNORE INTO released_videos (video_id)
             SELECT i.value FROM json_each(?) AS i
             WHERE NOT EXISTS (SELECT 1 FROM registered_videos r WHERE r.video_id = i.value)",
        )
        .bind(Json(ids))
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Holds write intent until the table is published so a concurrent delete or expiry cannot
    /// finish cleaning up and then have a play publish the file again.
    pub(crate) async fn sample_table_write(
        &self,
        video_id: &str,
    ) -> Result<Option<Transaction<'static, Sqlite>>, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let allowed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM released_videos WHERE video_id = ?1)
                 OR EXISTS (SELECT 1 FROM registered_videos WHERE video_id = ?1
                            AND (expires_at IS NULL OR expires_at > ?2))",
        )
        .bind(video_id)
        .bind(unix_now())
        .fetch_one(&mut *tx)
        .await?;
        Ok(allowed.then_some(tx))
    }

    /// The ordered lists for the requested ids, using all parseable names in the store.
    pub async fn play_egress(
        &self,
        ids: &[String],
        now: i64,
    ) -> Result<Option<Vec<Vec<EgressName>>>, StoreError> {
        self.play_egress_with(ids, now, |_| true, &[EgressName::default()])
            .await
    }

    /// Routes registered parts through their configured list and released parts through
    /// `released_egresses`, using the same snapshot that admits the request.
    pub(crate) async fn play_egress_with(
        &self,
        ids: &[String],
        now: i64,
        configured: impl Fn(&EgressName) -> bool,
        released_egresses: &[EgressName],
    ) -> Result<Option<Vec<Vec<EgressName>>>, StoreError> {
        #[derive(sqlx::FromRow)]
        struct PlayRow {
            egress: Option<Json<Vec<String>>>,
            released: bool,
        }

        let rows: Vec<PlayRow> = sqlx::query_as(
            "SELECT r.egress, v.video_id IS NOT NULL AS released
             FROM json_each(?) AS ids
             LEFT JOIN registered_videos r ON r.video_id = ids.value
                 AND (r.expires_at IS NULL OR r.expires_at > ?)
             LEFT JOIN released_videos v ON v.video_id = ids.value
             ORDER BY ids.key",
        )
        .bind(Json(ids))
        .bind(now)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                if let Some(names) = row.egress {
                    let egress: Vec<_> = parse_names(names.0).filter(&configured).collect();
                    return (!egress.is_empty()).then_some(egress);
                }
                row.released.then(|| released_egresses.to_vec())
            })
            .collect())
    }
}
