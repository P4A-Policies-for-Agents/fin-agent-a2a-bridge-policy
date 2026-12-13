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
    /// The config payload (`Null` on every tombstone).
    pub payload: serde_json::Value,
    pub deleted: bool,
    pub updated_at_ms: u64,
}

/// Records (live and tombstones) one replica keeps per task. Bounds the key's size: the
/// oldest prunable records are dropped first, see [`write`].
pub const MAX_RECORDS_PER_REPLICA: usize = 20;

fn push_key<S: DataStorage>(store: &Store<'_, S>, replica: &str, task_id: &str) -> String {
    store.key(replica, &format!("push:{task_id}"))
}

/// Outcome of [`upsert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upserted {
    Stored,
    /// This replica's record list is full of records that cannot be pruned; nothing written.
    NoRoom,
}

/// Writes (or replaces) a config in this replica's list, stamped strictly after any previous
/// record of the same id on this replica so a re-create beats its own tombstone.
pub async fn upsert<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
    payload: serde_json::Value,
    now_ms: u64,
) -> Result<Upserted, StoreError> {
    let others = other_records(store, task_id).await;
    let stored = write(store, task_id, config_id, Some(payload), now_ms, &others).await?;
    Ok(if stored { Upserted::Stored } else { Upserted::NoRoom })
}

/// Marks a config deleted. Writes only when a live config with that id exists (on any
/// replica); returns whether it did. The tombstone is written on this replica, even if the
/// config lives on another one, so it out-ranks it by timestamp at read time. It keeps only
/// the id and the flag: the payload (url, token, credentials) is dropped.
pub async fn tombstone<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
    now_ms: u64,
) -> Result<bool, StoreError> {
    if get(store, task_id, config_id).await.is_none() {
        return Ok(false);
    }
    let others = other_records(store, task_id).await;
    write(store, task_id, config_id, None, now_ms, &others).await
}

/// Raw records of every other replica, used to decide which of ours may be pruned.
async fn other_records<S: DataStorage>(store: &Store<'_, S>, task_id: &str) -> Vec<PushRecord> {
    let mut out = Vec::new();
    for r in store.replicas().await {
        if r == store.replica_id {
            continue;
        }
        if let Some(records) = store.get_lenient::<Vec<PushRecord>>(&push_key(store, &r, task_id)).await {
            out.extend(records);
        }
    }
    out
}

/// Whether dropping `rec` from this replica's list leaves every config's resolved state
/// unchanged. A tombstone is load-bearing while another replica still holds a live record
/// of that id it out-ranks; a live record is dead weight once another replica's tombstone
/// out-ranks it.
fn prunable(rec: &PushRecord, others: &[PushRecord]) -> bool {
    let same = others.iter().filter(|o| o.config_id == rec.config_id);
    if rec.deleted {
        !same.clone().any(|o| !o.deleted && o.updated_at_ms <= rec.updated_at_ms)
    } else {
        same.clone().any(|o| o.deleted && o.updated_at_ms >= rec.updated_at_ms)
    }
}

/// Drops prunable records, oldest tombstones first, then dead live records, until the list
/// fits [`MAX_RECORDS_PER_REPLICA`] (never the record just written).
fn prune(list: &mut Vec<PushRecord>, keep: &str, others: &[PushRecord]) {
    for tombstones in [true, false] {
        while list.len() > MAX_RECORDS_PER_REPLICA {
            let oldest = list
                .iter()
                .enumerate()
                .filter(|(_, r)| r.deleted == tombstones && r.config_id != keep && prunable(r, others))
                .min_by_key(|(_, r)| r.updated_at_ms)
                .map(|(i, _)| i);
            match oldest {
                Some(i) => {
                    list.remove(i);
                }
                None => break,
            }
        }
    }
}

/// Applies the write and prunes. A config write that still does not fit is refused
/// (`Ok(false)`); a tombstone is always kept, since dropping it could revive a config, and
/// load-bearing tombstones are bounded by the live configs other replicas hold.
async fn write<S: DataStorage>(
    store: &Store<'_, S>,
    task_id: &str,
    config_id: &str,
    payload: Option<serde_json::Value>,
    now_ms: u64,
    others: &[PushRecord],
) -> Result<bool, StoreError> {
    let key = push_key(store, &store.replica_id, task_id);
    store
        .modify::<Vec<PushRecord>, _>(&key, |list| {
            let deleted = payload.is_none();
            let payload = payload.clone().unwrap_or(serde_json::Value::Null);
            match list.iter_mut().find(|r| r.config_id == config_id) {
                Some(rec) => {
                    rec.updated_at_ms = now_ms.max(rec.updated_at_ms.saturating_add(1));
                    rec.deleted = deleted;
                    rec.payload = payload;
                }
                None => list.push(PushRecord { config_id: config_id.to_string(), payload, deleted, updated_at_ms: now_ms }),
            }
            prune(list, config_id, others);
            deleted || list.len() <= MAX_RECORDS_PER_REPLICA
        })
        .await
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

/// This replica's raw records for a task (test inspection only).
#[cfg(test)]
pub async fn own_records<S: DataStorage>(store: &Store<'_, S>, task_id: &str) -> Vec<PushRecord> {
    store.get_lenient(&push_key(store, &store.replica_id, task_id)).await.unwrap_or_default()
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
