// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Push-notification configs, gossip-safe.
//!
//! Each replica keeps `pod:{r}:push:{task_id}`: a list of records keyed by config id. Deleting
//! a config writes a tombstone record (never `delete`). Readers fan out across replicas and
//! resolve each config id to its record with the latest `updated_at_ms` (tombstone wins ties).

use pdk::data_storage::DataStorage;
use serde::{Deserialize, Serialize};

use super::registry::{Store, StoreError};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PushRecord {
    pub config_id: String,
    /// The config payload (`Null` on a tombstone written for a config this replica never held).
    pub payload: serde_json::Value,
    pub deleted: bool,
    pub updated_at_ms: u64,
}

fn push_key<S: DataStorage>(store: &Store<'_, S>, replica: &str, task_id: &str) -> String {
    store.key(replica, &format!("push:{task_id}"))
}

/// Writes (or replaces) a config in this replica's list, stamped strictly after any previous
/// record of the same id on this replica so a re-create beats its own tombstone.
pub async fn upsert<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
    payload: serde_json::Value,
    now_ms: u64,
) -> Result<(), StoreError> {
    write(store, task_id, config_id, Some(payload), now_ms).await
}

/// Marks a config deleted. Always writes a record on this replica, even if the config lives
/// on another one, so the tombstone out-ranks it by timestamp at read time.
pub async fn tombstone<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
    now_ms: u64,
) -> Result<(), StoreError> {
    write(store, task_id, config_id, None, now_ms).await
}

async fn write<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
    payload: Option<serde_json::Value>,
    now_ms: u64,
) -> Result<(), StoreError> {
    let key = push_key(store, &store.replica_id, task_id);
    store
        .modify::<Vec<PushRecord>, _>(&key, |list| {
            let deleted = payload.is_none();
            match list.iter_mut().find(|r| r.config_id == config_id) {
                Some(rec) => {
                    rec.updated_at_ms = now_ms.max(rec.updated_at_ms.saturating_add(1));
                    rec.deleted = deleted;
                    if let Some(p) = &payload {
                        rec.payload = p.clone();
                    }
                }
                None => list.push(PushRecord {
                    config_id: config_id.to_string(),
                    payload: payload.clone().unwrap_or(serde_json::Value::Null),
                    deleted,
                    updated_at_ms: now_ms,
                }),
            }
            true
        })
        .await?;
    Ok(())
}

/// Resolved view of all configs of a task (live ones only), ordered by config id.
pub async fn list<S: DataStorage>(store: &Store<'_, S>, task_id: &str) -> Vec<PushRecord> {
    let mut best: Vec<PushRecord> = Vec::new();
    for r in store.replicas().await {
        let key = push_key(store, &r, task_id);
        let Some(records) = store.get_lenient::<Vec<PushRecord>>(&key).await else { continue };
        for rec in records {
            match best.iter_mut().find(|b| b.config_id == rec.config_id) {
                Some(cur) => {
                    let newer = rec.updated_at_ms > cur.updated_at_ms
                        || (rec.updated_at_ms == cur.updated_at_ms && rec.deleted && !cur.deleted);
                    if newer {
                        *cur = rec;
                    }
                }
                None => best.push(rec),
            }
        }
    }
    best.retain(|r| !r.deleted);
    best.sort_by(|a, b| a.config_id.cmp(&b.config_id));
    best
}

/// One live config, or `None` if unknown or tombstoned.
pub async fn get<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
) -> Option<PushRecord> {
    list(store, task_id).await.into_iter().find(|r| r.config_id == config_id)
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn push_delete_is_tombstone() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            upsert(&a, "t", "c1", json!({"url": "https://x"}), 10).await.unwrap();
            assert!(get(&a, "t", "c1").await.is_some());
            tombstone(&a, "t", "c1", 20).await.unwrap();
            assert!(get(&a, "t", "c1").await.is_none());
            assert!(list(&a, "t").await.is_empty());
            // Re-create after tombstone wins.
            upsert(&a, "t", "c1", json!({"url": "https://y"}), 15).await.unwrap();
            let rec = get(&a, "t", "c1").await.unwrap();
            assert_eq!(rec.payload, json!({"url": "https://y"}));
        });
        assert_eq!(fake.deletes.get(), 0);
    }

    #[test]
    fn tombstone_on_b_hides_config_written_on_a() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            upsert(&a, "t", "c1", json!(1), 10).await.unwrap();
            upsert(&a, "t", "c2", json!(2), 10).await.unwrap();
            assert_eq!(list(&b, "t").await.len(), 2);
            tombstone(&b, "t", "c1", 11).await.unwrap();
            let live = list(&a, "t").await;
            assert_eq!(live.len(), 1);
            assert_eq!(live[0].config_id, "c2");
        });
    }

    #[test]
    fn tombstone_wins_timestamp_tie() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            upsert(&a, "t", "c1", json!(1), 10).await.unwrap();
            tombstone(&b, "t", "c1", 10).await.unwrap();
            assert!(get(&a, "t", "c1").await.is_none());
        });
    }
}
