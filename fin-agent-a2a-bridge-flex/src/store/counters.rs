// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Per-replica counters, summed across replicas on read (`pod:{r}:cnt:{name}`).
//!
//! Each replica increments only its own key (local CAS), so concurrent replicas never lose
//! each other's increments to gossip. The sum is eventually consistent: replicas can briefly
//! under-count each other, which makes any limit built on it best-effort.

use pdk::data_storage::DataStorage;

use super::registry::{Store, StoreError};

impl<S: DataStorage> Store<'_, S> {
    /// Increments this replica's counter `name`; returns its new local value.
    pub async fn bump_counter(&self, name: &str) -> Result<u32, StoreError> {
        let key = self.own_key(&format!("cnt:{name}"));
        let mut after = 0;
        self.modify::<u32, _>(&key, |n| {
            *n = n.saturating_add(1);
            after = *n;
            true
        })
        .await?;
        Ok(after)
    }

    /// Sum of counter `name` over all replicas; unreadable replicas count as zero.
    pub async fn sum_counter(&self, name: &str) -> u32 {
        let mut total: u32 = 0;
        for r in self.replicas().await {
            let key = self.key(&r, &format!("cnt:{name}"));
            if let Some(n) = self.get_lenient::<u32>(&key).await {
                total = total.saturating_add(n);
            }
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    #[test]
    fn counters_are_per_replica_and_summed() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            assert_eq!(a.bump_counter("x").await.unwrap(), 1);
            assert_eq!(a.bump_counter("x").await.unwrap(), 2);
            assert_eq!(b.bump_counter("x").await.unwrap(), 1);
            assert_eq!(a.sum_counter("x").await, 3);
            assert_eq!(b.sum_counter("x").await, 3);
            assert_eq!(a.sum_counter("other").await, 0);
        });
    }
}
