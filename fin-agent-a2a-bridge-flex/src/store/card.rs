// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Agent Card procedure cache, gossip-safe.
//!
//! Each replica writes only `pod:{r}:card` (plain put, never `delete`); readers fan out and
//! take the freshest entry across replicas. An entry carries its own validity window so a
//! failure fallback can expire sooner than a successful fetch.

use pdk::data_storage::{DataStorage, StoreMode};
use serde::{Deserialize, Serialize};

use super::registry::{Store, StoreError};
use crate::fin::capabilities::Procedure;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CardEntry {
    pub fetched_at_ms: u64,
    /// How long after `fetched_at_ms` the entry may be served.
    pub valid_for_ms: u64,
    /// The discovery user the procedures were fetched for; a changed setting invalidates it.
    pub discovery_user: String,
    pub procedures: Vec<Procedure>,
}

impl CardEntry {
    fn serves(&self, now_ms: u64, discovery_user: &str) -> bool {
        self.discovery_user == discovery_user
            // Ignore entries claiming a fetch time implausibly far ahead (clock skew or junk).
            && self.fetched_at_ms <= now_ms.saturating_add(self.valid_for_ms)
            && now_ms.saturating_sub(self.fetched_at_ms) < self.valid_for_ms
    }
}

impl<S: DataStorage> Store<'_, S> {
    /// Writes this replica's card entry (plain put).
    pub async fn save_card(&self, entry: &CardEntry) -> Result<(), StoreError> {
        self.put(&self.own_key("card"), &StoreMode::Always, entry).await
    }

    /// The freshest entry across replicas that may still be served for `discovery_user`.
    /// Unreadable replicas are skipped.
    pub async fn fresh_card(&self, now_ms: u64, discovery_user: &str) -> Option<CardEntry> {
        let mut best: Option<CardEntry> = None;
        for r in self.replicas().await {
            let Some(e) = self.get_lenient::<CardEntry>(&self.key(&r, "card")).await else { continue };
            if best.as_ref().is_none_or(|b| e.fetched_at_ms > b.fetched_at_ms) {
                best = Some(e);
            }
        }
        best.filter(|e| e.serves(now_ms, discovery_user))
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    fn entry(at: u64, valid: u64, user: &str, id: &str) -> CardEntry {
        let procedures = vec![Procedure { id: id.into(), name: "n".into(), description: "d".into() }];
        CardEntry { fetched_at_ms: at, valid_for_ms: valid, discovery_user: user.into(), procedures }
    }

    /// FakeStorage path: freshest-across-replicas read, own-key writes, no deletes.
    #[test]
    fn freshest_entry_across_replicas_wins_and_expires() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            assert!(a.fresh_card(0, "svc").await.is_none());
            a.save_card(&entry(1_000, 10_000, "svc", "old")).await.unwrap();
            b.save_card(&entry(2_000, 10_000, "svc", "new")).await.unwrap();
            assert_eq!(a.fresh_card(5_000, "svc").await.unwrap().procedures[0].id, "new");
            assert_eq!(b.fresh_card(5_000, "svc").await.unwrap().procedures[0].id, "new");
            // Plain put overwrites this replica's own key.
            a.save_card(&entry(3_000, 10_000, "svc", "newer")).await.unwrap();
            assert_eq!(b.fresh_card(5_000, "svc").await.unwrap().procedures[0].id, "newer");
            assert_eq!(fake.deletes.get(), 0);
            let own: Vec<String> = fake.writes.borrow().iter().filter(|k| k.contains(":card")).cloned().collect();
            assert_eq!(own, ["pod:a:card", "pod:b:card", "pod:a:card"]);
            // Expired and wrong-user entries are not served.
            assert!(a.fresh_card(13_000, "svc").await.is_none());
            assert!(a.fresh_card(5_000, "other").await.is_none());
        });
    }

    /// The stored value holds only Fin-derived data: nothing from the request (URL, Host).
    #[test]
    fn card_entry_has_no_request_derived_field() {
        let v = serde_json::to_value(entry(1, 2, "svc", "p")).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["discovery_user", "fetched_at_ms", "procedures", "valid_for_ms"]);
    }

    #[test]
    fn per_entry_validity_and_corrupt_values() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            // A failure fallback is an entry with a short window and no procedures.
            let mut failed = entry(1_000, 30_000, "svc", "x");
            failed.procedures.clear();
            a.save_card(&failed).await.unwrap();
            assert!(a.fresh_card(30_999, "svc").await.is_some());
            assert!(a.fresh_card(31_000, "svc").await.is_none());
            fake.plant("pod:a:card", "not json");
            assert!(a.fresh_card(1_000, "svc").await.is_none(), "corrupt entry is a miss, not an error");
            // An entry from the far future is ignored.
            a.save_card(&entry(u64::MAX / 2, 10_000, "svc", "x")).await.unwrap();
            assert!(a.fresh_card(1_000, "svc").await.is_none());
        });
    }
}
