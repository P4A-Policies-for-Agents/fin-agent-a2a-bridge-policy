// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Replica registry and the Store handle (fan-out reads across replicas).

use pdk::data_storage::{DataStorage, DataStorageError, StoreMode};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Key of the shared replica-id set; the only key not under `pod:{replica}:`.
pub(super) const REGISTRY_KEY: &str = "replica-registry";
/// Bounded CAS retries for read-modify-write cycles.
pub(super) const MAX_CAS_RETRIES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// A CAS / Absent write lost a race (retriable).
    CasConflict,
    /// CAS retries exhausted.
    Contention,
    /// The storage backend failed.
    Storage(String),
    /// A stored value could not be (de)serialized.
    Codec(String),
    /// A bounded list is at its cap (see [`super::events::MAX_EVENTS_PER_TASK`]).
    Full,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::CasConflict => write!(f, "storage write conflict"),
            StoreError::Contention => write!(f, "storage contention: CAS retries exhausted"),
            StoreError::Storage(e) => write!(f, "storage error: {e}"),
            StoreError::Codec(e) => write!(f, "storage codec error: {e}"),
            StoreError::Full => write!(f, "storage list is at its cap"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<DataStorageError> for StoreError {
    fn from(e: DataStorageError) -> Self {
        match e {
            DataStorageError::CasMismatch => StoreError::CasConflict,
            other => StoreError::Storage(other.to_string()),
        }
    }
}

/// Handle over a [`DataStorage`] scoped to one replica.
///
/// Writes only touch keys under `pod:{replica_id}:` (plus the shared `replica-registry`);
/// reads fan out across all registered replicas. Nothing is ever deleted: gossip tombstones
/// can resurrect or destroy entries, so removal is modelled in data and TTL does the cleanup.
pub struct Store<'a, S: DataStorage> {
    pub(super) storage: &'a S,
    pub(super) replica_id: String,
}

impl<'a, S: DataStorage> Store<'a, S> {
    pub fn new(storage: &'a S, replica_id: &str) -> Self {
        Store { storage, replica_id: replica_id.to_string() }
    }

    pub fn replica_id(&self) -> &str {
        &self.replica_id
    }

    pub(super) fn key(&self, replica: &str, suffix: &str) -> String {
        format!("pod:{replica}:{suffix}")
    }

    pub(super) fn own_key(&self, suffix: &str) -> String {
        self.key(&self.replica_id, suffix)
    }

    /// Adds this replica to the shared registry (idempotent, CAS retry loop).
    ///
    /// Cross-replica CAS is local-only under gossip, so two replicas registering concurrently
    /// can drop one entry. Readers compensate by always including their own replica id in the
    /// fan-out set (see [`Store::replicas`]).
    pub async fn register_replica(&self) -> Result<(), StoreError> {
        let me = self.replica_id.clone();
        self.modify::<Vec<String>, _>(REGISTRY_KEY, |set| {
            if set.contains(&me) {
                false
            } else {
                set.push(me.clone());
                true
            }
        })
        .await?;
        Ok(())
    }

    /// Re-asserts this replica in the shared registry when it is missing.
    ///
    /// `configure` registers once, but a concurrent registration by another replica can
    /// drop this entry under gossip (CAS is replica-local). Calling this per request costs
    /// one registry read in the common case and heals a dropped entry on the next request,
    /// so other replicas' fan-out reads find this replica's keys again.
    pub async fn ensure_registered(&self) -> Result<(), StoreError> {
        match self.get_at::<Vec<String>>(REGISTRY_KEY).await? {
            Some((set, _)) if set.contains(&self.replica_id) => Ok(()),
            _ => self.register_replica().await,
        }
    }

    /// Replica ids to fan out over: self first, then the registry contents (de-duped).
    /// An unreadable registry degrades to just this replica.
    pub(super) async fn replicas(&self) -> Vec<String> {
        let mut out = vec![self.replica_id.clone()];
        if let Ok(Some((set, _))) = self.get_at::<Vec<String>>(REGISTRY_KEY).await {
            for r in set {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Reads and decodes `key`; `Ok(None)` when absent.
    pub(super) async fn get_at<T: DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<(T, String)>, StoreError> {
        match self.storage.get::<String>(key).await? {
            None => Ok(None),
            Some((text, version)) => {
                let value = serde_json::from_str(&text).map_err(|e| StoreError::Codec(e.to_string()))?;
                Ok(Some((value, version)))
            }
        }
    }

    /// Reads `key` on another replica, treating any failure as "not there".
    pub(super) async fn get_lenient<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.get_at::<T>(key).await.ok().flatten().map(|(v, _)| v)
    }

    pub(super) async fn put<T: Serialize>(
        &self,
        key: &str,
        mode: &StoreMode,
        value: &T,
    ) -> Result<(), StoreError> {
        let text = serde_json::to_string(value).map_err(|e| StoreError::Codec(e.to_string()))?;
        self.storage.store(key, mode, &text).await?;
        Ok(())
    }

    /// CAS-retry read-modify-write. `f` returns whether it changed the value; `Ok(false)`
    /// means nothing was written. A missing key starts from `T::default()` via `Absent`.
    pub(super) async fn modify<T, F>(&self, key: &str, mut f: F) -> Result<bool, StoreError>
    where
        T: Default + Serialize + DeserializeOwned,
        F: FnMut(&mut T) -> bool,
    {
        for _ in 0..MAX_CAS_RETRIES {
            let (mut value, mode) = match self.get_at::<T>(key).await? {
                Some((v, version)) => (v, StoreMode::Cas(version)),
                None => (T::default(), StoreMode::Absent),
            };
            if !f(&mut value) {
                return Ok(false);
            }
            match self.put(key, &mode, &value).await {
                Ok(()) => return Ok(true),
                Err(StoreError::CasConflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(StoreError::Contention)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    #[test]
    fn register_is_idempotent_and_shared() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            assert_eq!(a.replicas().await, vec!["a".to_string(), "b".to_string()]);
            assert_eq!(b.replicas().await, vec!["b".to_string(), "a".to_string()]);
        });
    }

    #[test]
    fn ensure_registered_heals_a_dropped_entry() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            a.register_replica().await.unwrap();
            // Another replica's concurrent write dropped "a" from the set.
            fake.plant(REGISTRY_KEY, "[\"b\"]");
            a.ensure_registered().await.unwrap();
            let (set, _) = a.get_at::<Vec<String>>(REGISTRY_KEY).await.unwrap().unwrap();
            assert_eq!(set, vec!["b".to_string(), "a".to_string()]);
            // Present: no write.
            let before = fake.attempts.get();
            a.ensure_registered().await.unwrap();
            assert_eq!(fake.attempts.get(), before);
        });
    }

    #[test]
    fn unregistered_replica_still_sees_itself() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        assert_eq!(block_on(a.replicas()), vec!["a".to_string()]);
    }

    #[test]
    fn contention_after_bounded_retries() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        fake.plant(REGISTRY_KEY, "[\"b\"]"); // key exists, so the write is a CAS
        fake.fail_cas_always.set(true);
        let err = block_on(a.register_replica()).unwrap_err();
        assert_eq!(err, StoreError::Contention);
        assert_eq!(fake.attempts.get(), MAX_CAS_RETRIES);
    }
}
