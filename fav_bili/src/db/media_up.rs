use std::{cmp::Reverse, collections::HashMap};

use anyhow::Result;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, IntoActiveModel as _, QueryFilter as _,
    TransactionTrait as _, sea_query::OnConflict,
};

use super::{CHUNK_SIZE, Db};
use crate::entity::{media_up, up};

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

    /// Upsert authoritative primary-owner `media_up` links (`is_owner = true`), upgrading existing
    /// `(id, up_id)` rows from `is_owner = 0` -> `1` while preserving `from_up_feed`.
    pub async fn upsert_owner_media_ups(
        &self,
        media_ups: impl IntoIterator<Item = media_up::Model>,
    ) -> Result<()> {
        let mut dedup: HashMap<(i64, i64), media_up::Model> = HashMap::new();
        for mut m in media_ups {
            m.is_owner = true;
            dedup
                .entry((m.id, m.up_id))
                .and_modify(|existing| {
                    existing.from_up_feed |= m.from_up_feed;
                    existing.is_owner = true;
                })
                .or_insert(m);
        }
        if dedup.is_empty() {
            return Ok(());
        }
        let mut items: Vec<media_up::Model> = dedup.into_values().collect();
        items.sort_by_key(|m| (m.id, m.up_id));

        let txn = self.conn.begin().await?;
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
            .filter(
                Condition::all()
                    .add(media_up::Column::UpId.eq(up_id))
                    .add(media_up::Column::FromUpFeed.eq(true)),
            )
            .all(&self.conn)
            .await
            .map_err(Into::into)
            .map(|res| res.into_iter().map(|m| m.id).collect())
    }

    pub async fn get_up_ids_of_media(&self, media_id: i64) -> Result<Vec<i64>> {
        media_up::Entity::find()
            .filter(media_up::Column::Id.eq(media_id))
            .all(&self.conn)
            .await
            .map_err(Into::into)
            .map(|res| res.into_iter().map(|m| m.up_id).collect())
    }

    /// Resolve the primary `(up_id, up_name)` for each requested `media_id` in chunks of
    /// [`CHUNK_SIZE`], ranking multiple `media_up` links deterministically by:
    /// `(is_owner DESC, non-placeholder name DESC, from_up_feed DESC, up_id ASC)`.
    pub async fn primary_ups_for_media_ids(
        &self,
        media_ids: &[i64],
    ) -> Result<HashMap<i64, (i64, String)>> {
        if media_ids.is_empty() {
            return Ok(HashMap::new());
        }
        type RankKey = (bool, bool, bool, Reverse<i64>);
        let mut best: HashMap<i64, (RankKey, i64, String)> = HashMap::new();

        for chunk in media_ids.chunks(CHUNK_SIZE) {
            let rows = media_up::Entity::find()
                .find_also_related(up::Entity)
                .filter(media_up::Column::Id.is_in(chunk.iter().copied()))
                .all(&self.conn)
                .await?;

            for (mu, maybe_up) in rows {
                let Some(up_row) = maybe_up else {
                    continue;
                };
                let non_placeholder = !is_placeholder_up_name(up_row.up_id, &up_row.name);
                let key: RankKey = (
                    mu.is_owner,
                    non_placeholder,
                    mu.from_up_feed,
                    Reverse(up_row.up_id),
                );
                best.entry(mu.id)
                    .and_modify(|existing| {
                        if key > existing.0 {
                            *existing = (key, up_row.up_id, up_row.name.clone());
                        }
                    })
                    .or_insert_with(|| (key, up_row.up_id, up_row.name));
            }
        }

        Ok(best
            .into_iter()
            .map(|(media_id, (_, up_id, name))| (media_id, (up_id, name)))
            .collect())
    }
}
