use std::{cmp::Reverse, collections::HashMap};

use anyhow::Result;
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait as _, DatabaseBackend, EntityTrait as _,
    IntoActiveModel as _, JoinType, QueryFilter as _, QuerySelect as _, RelationTrait as _,
    Statement, TransactionTrait as _,
    sea_query::{Expr, OnConflict},
};

use super::{CHUNK_SIZE, Db};
use crate::entity::{media_up, up};

/// Resolved primary UP metadata for a media, distinguishing an authoritative owner
/// (`is_owner == true`) from a fallback relationship (`is_owner == false`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryUp {
    pub up_id: i64,
    pub name: String,
    pub is_owner: bool,
}

/// Returns `true` if `name` is empty or the synthetic placeholder `up_{up_id}` generated when a
/// season archive lacks creator metadata (`action/fetch.rs`).
pub fn is_placeholder_up_name(up_id: i64, name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty() || trimmed == format!("up_{up_id}")
}

/// Return `Some(trimmed_name)` only when `name` is a real creator name (not empty and not the
/// synthetic `up_{up_id}` placeholder).
pub fn real_up_name(up_id: i64, name: &str) -> Option<&str> {
    if is_placeholder_up_name(up_id, name) {
        None
    } else {
        Some(name.trim())
    }
}

impl Db {
    pub async fn upsert_media_ups(
        &self,
        media_ups: impl IntoIterator<Item = media_up::Model>,
    ) -> Result<()> {
        let items: Vec<media_up::Model> = media_ups.into_iter().collect();
        if items.is_empty() {
            return Ok(());
        }
        let txn = self.conn.begin().await?;
        for chunk in items.chunks(CHUNK_SIZE) {
            media_up::Entity::insert_many(chunk.iter().cloned().map(|m| m.into_active_model()))
                .on_conflict_do_nothing()
                .exec_without_returning(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Upsert authoritative primary-owner `media_up` links (`is_owner = true`), demoting any stale
    /// previous owner links for the same `media_id` (`up_id != m.up_id`) within the same
    /// transaction while preserving `from_up_feed`.
    pub async fn upsert_owner_media_ups(
        &self,
        media_ups: impl IntoIterator<Item = media_up::Model>,
    ) -> Result<()> {
        // Keep at most one authoritative owner per `media_id` in the batch.
        let mut by_media: HashMap<i64, media_up::Model> = HashMap::new();
        for mut m in media_ups {
            m.is_owner = true;
            by_media
                .entry(m.id)
                .and_modify(|existing| {
                    if existing.up_id == m.up_id {
                        existing.from_up_feed |= m.from_up_feed;
                        existing.is_owner = true;
                    } else {
                        *existing = m.clone();
                    }
                })
                .or_insert(m);
        }
        if by_media.is_empty() {
            return Ok(());
        }
        let mut items: Vec<media_up::Model> = by_media.into_values().collect();
        items.sort_by_key(|m| (m.id, m.up_id));

        let txn = self.conn.begin().await?;
        for m in &items {
            media_up::Entity::update_many()
                .col_expr(media_up::Column::IsOwner, Expr::value(false))
                .filter(
                    Condition::all()
                        .add(media_up::Column::Id.eq(m.id))
                        .add(media_up::Column::UpId.ne(m.up_id))
                        .add(media_up::Column::IsOwner.eq(true)),
                )
                .exec(&txn)
                .await?;
        }
        for chunk in items.chunks(CHUNK_SIZE) {
            media_up::Entity::insert_many(chunk.iter().cloned().map(|m| m.into_active_model()))
                .on_conflict(
                    OnConflict::columns([media_up::Column::Id, media_up::Column::UpId])
                        .update_column(media_up::Column::IsOwner)
                        .to_owned(),
                )
                .exec_without_returning(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Upsert `media_up` links observed directly in a UP's published channel feed.
    /// Always persists `from_up_feed = true`, upgrading any existing `(id, up_id)` row previously
    /// discovered via favorite sets or `/view` backfill from `false` -> `true` while preserving
    /// `is_owner`.
    pub async fn upsert_up_feed_media_ups(
        &self,
        media_ups: impl IntoIterator<Item = media_up::Model>,
    ) -> Result<()> {
        let items: Vec<media_up::Model> = media_ups
            .into_iter()
            .map(|mut m| {
                m.from_up_feed = true;
                m
            })
            .collect();
        if items.is_empty() {
            return Ok(());
        }
        let txn = self.conn.begin().await?;
        for chunk in items.chunks(CHUNK_SIZE) {
            media_up::Entity::insert_many(chunk.iter().cloned().map(|m| m.into_active_model()))
                .on_conflict(
                    OnConflict::columns([media_up::Column::Id, media_up::Column::UpId])
                        .update_column(media_up::Column::FromUpFeed)
                        .to_owned(),
                )
                .exec_without_returning(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    pub async fn get_up_feed_media_ids(&self, up_id: i64) -> Result<Vec<i64>> {
        media_up::Entity::find()
            .select_only()
            .column(media_up::Column::Id)
            .filter(
                Condition::all()
                    .add(media_up::Column::UpId.eq(up_id))
                    .add(media_up::Column::FromUpFeed.eq(true)),
            )
            .into_tuple::<i64>()
            .all(&self.conn)
            .await
            .map_err(Into::into)
    }

    pub async fn get_up_ids_of_media(&self, media_id: i64) -> Result<Vec<i64>> {
        media_up::Entity::find()
            .select_only()
            .column(media_up::Column::UpId)
            .filter(media_up::Column::Id.eq(media_id))
            .into_tuple::<i64>()
            .all(&self.conn)
            .await
            .map_err(Into::into)
    }

    /// Inspect `media_up` columns via read-only `PRAGMA table_info('media_up')` so read-only
    /// commands (`fav doctor`, `fav rename --dry-run`) work cleanly on pre-Migration-#5 databases.
    async fn media_up_optional_columns(&self) -> Result<(bool, bool)> {
        let rows = self
            .conn
            .query_all(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA table_info('media_up');",
            ))
            .await?;
        let mut has_is_owner = false;
        let mut has_from_up_feed = false;
        for row in rows {
            if let Ok(name) = row.try_get::<String>("", "name") {
                if name == "is_owner" {
                    has_is_owner = true;
                } else if name == "from_up_feed" {
                    has_from_up_feed = true;
                }
            }
        }
        Ok((has_is_owner, has_from_up_feed))
    }

    /// Resolve the primary [`PrimaryUp`] (including whether `is_owner` is authoritative) for each
    /// requested `media_id` in chunks of [`CHUNK_SIZE`], ranking multiple `media_up` links
    /// deterministically by:
    /// `(is_owner DESC, non-placeholder name DESC, from_up_feed DESC, up_id ASC)`.
    ///
    /// Gracefully degrades on unmigrated read-only databases lacking `media_up.is_owner` (or
    /// `from_up_feed`), treating missing columns as `false`.
    pub async fn primary_up_infos_for_media_ids(
        &self,
        media_ids: &[i64],
    ) -> Result<HashMap<i64, PrimaryUp>> {
        if media_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let (has_is_owner, has_from_up_feed) = self.media_up_optional_columns().await?;

        type RankKey = (bool, bool, bool, Reverse<i64>);
        let mut best: HashMap<i64, (RankKey, PrimaryUp)> = HashMap::new();

        let mut record_row =
            |media_id: i64, is_owner: bool, from_up_feed: bool, up_id: i64, up_name: String| {
                let non_placeholder = !is_placeholder_up_name(up_id, &up_name);
                let key: RankKey = (is_owner, non_placeholder, from_up_feed, Reverse(up_id));
                best.entry(media_id)
                    .and_modify(|existing| {
                        if key > existing.0 {
                            *existing = (
                                key,
                                PrimaryUp {
                                    up_id,
                                    name: up_name.clone(),
                                    is_owner,
                                },
                            );
                        }
                    })
                    .or_insert_with(|| {
                        (
                            key,
                            PrimaryUp {
                                up_id,
                                name: up_name,
                                is_owner,
                            },
                        )
                    });
            };

        for chunk in media_ids.chunks(CHUNK_SIZE) {
            if has_is_owner && has_from_up_feed {
                let rows = media_up::Entity::find()
                    .find_also_related(up::Entity)
                    .filter(media_up::Column::Id.is_in(chunk.iter().copied()))
                    .all(&self.conn)
                    .await?;
                for (mu, maybe_up) in rows {
                    let Some(up_row) = maybe_up else {
                        continue;
                    };
                    record_row(
                        mu.id,
                        mu.is_owner,
                        mu.from_up_feed,
                        up_row.up_id,
                        up_row.name,
                    );
                }
            } else if has_from_up_feed {
                let rows: Vec<(i64, bool, i64, String)> = media_up::Entity::find()
                    .join(JoinType::InnerJoin, media_up::Relation::Up.def())
                    .select_only()
                    .column(media_up::Column::Id)
                    .column(media_up::Column::FromUpFeed)
                    .column(up::Column::UpId)
                    .column(up::Column::Name)
                    .filter(media_up::Column::Id.is_in(chunk.iter().copied()))
                    .into_tuple()
                    .all(&self.conn)
                    .await?;
                for (media_id, from_up_feed, up_id, up_name) in rows {
                    record_row(media_id, false, from_up_feed, up_id, up_name);
                }
            } else {
                let rows: Vec<(i64, i64, String)> = media_up::Entity::find()
                    .join(JoinType::InnerJoin, media_up::Relation::Up.def())
                    .select_only()
                    .column(media_up::Column::Id)
                    .column(up::Column::UpId)
                    .column(up::Column::Name)
                    .filter(media_up::Column::Id.is_in(chunk.iter().copied()))
                    .into_tuple()
                    .all(&self.conn)
                    .await?;
                for (media_id, up_id, up_name) in rows {
                    record_row(media_id, false, false, up_id, up_name);
                }
            }
        }

        Ok(best
            .into_iter()
            .map(|(media_id, (_, info))| (media_id, info))
            .collect())
    }

    /// Resolve the primary `(up_id, up_name)` for each requested `media_id` in chunks of
    /// [`CHUNK_SIZE`], ranking multiple `media_up` links deterministically by:
    /// `(is_owner DESC, non-placeholder name DESC, from_up_feed DESC, up_id ASC)`.
    pub async fn primary_ups_for_media_ids(
        &self,
        media_ids: &[i64],
    ) -> Result<HashMap<i64, (i64, String)>> {
        Ok(self
            .primary_up_infos_for_media_ids(media_ids)
            .await?
            .into_iter()
            .map(|(media_id, info)| (media_id, (info.up_id, info.name)))
            .collect())
    }
}
