// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Test-only in-memory `DataStorage` with write recording and CAS failure injection.

use pdk::data_storage::{DataStorage, DataStorageError, StoreMode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::task::{Context, Poll, Waker};

#[derive(Default)]
pub struct FakeStorage {
    data: RefCell<HashMap<String, (String, u32)>>,
    /// Keys of every successful write, in order.
    pub writes: RefCell<Vec<String>>,
    pub deletes: Cell<usize>,
    /// Every `store` call, successful or not.
    pub attempts: Cell<usize>,
    /// Reject the next write (any mode) with a CAS mismatch, once.
    pub fail_next_write: Cell<bool>,
    /// Reject every `Cas` write.
    pub fail_cas_always: Cell<bool>,
    /// Fail every write whose key contains this text with a backend error (not a CAS miss).
    pub fail_keys_containing: RefCell<Option<String>>,
}

impl FakeStorage {
    /// Writes a raw string value, bypassing the recording (to plant foreign/bad data).
    pub fn plant(&self, key: &str, raw: &str) {
        self.data.borrow_mut().insert(key.to_string(), (raw.to_string(), 1));
    }
}

impl DataStorage for FakeStorage {
    async fn get_keys(&self) -> Result<Vec<String>, DataStorageError> {
        Ok(self.data.borrow().keys().cloned().collect())
    }

    async fn store<T: Serialize>(
        &self,
        key: &str,
        mode: &StoreMode,
        item: &T,
    ) -> Result<(), DataStorageError> {
        self.attempts.set(self.attempts.get() + 1);
        if self.fail_next_write.replace(false) {
            return Err(DataStorageError::CasMismatch);
        }
        if self.fail_keys_containing.borrow().as_deref().is_some_and(|f| key.contains(f)) {
            return Err(DataStorageError::Unexpected("injected storage failure".into()));
        }
        let text = serde_json::to_string(item).map_err(|e| DataStorageError::Unexpected(e.to_string()))?;
        // The Store stores `String`s; unwrap the JSON string layer the fake adds.
        let raw: String = serde_json::from_str(&text).map_err(|e| DataStorageError::Unexpected(e.to_string()))?;
        let mut data = self.data.borrow_mut();
        let next_version = match (mode, data.get(key)) {
            (StoreMode::Always, cur) => cur.map_or(1, |c| c.1 + 1),
            (StoreMode::Absent, Some(_)) => return Err(DataStorageError::CasMismatch),
            (StoreMode::Absent, None) => 1,
            (StoreMode::Cas(v), cur) => {
                if self.fail_cas_always.get() {
                    return Err(DataStorageError::CasMismatch);
                }
                match cur {
                    Some((_, ver)) if ver.to_string() == *v => ver + 1,
                    _ => return Err(DataStorageError::CasMismatch),
                }
            }
        };
        data.insert(key.to_string(), (raw, next_version));
        self.writes.borrow_mut().push(key.to_string());
        Ok(())
    }

    async fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<(T, String)>, DataStorageError> {
        match self.data.borrow().get(key) {
            None => Ok(None),
            Some((raw, ver)) => {
                let quoted = serde_json::to_string(raw).map_err(|e| DataStorageError::Unexpected(e.to_string()))?;
                let item = serde_json::from_str(&quoted).map_err(|e| DataStorageError::Unexpected(e.to_string()))?;
                Ok(Some((item, ver.to_string())))
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<(), DataStorageError> {
        self.deletes.set(self.deletes.get() + 1);
        self.data.borrow_mut().remove(key);
        Ok(())
    }

    async fn delete_all(&self) -> Result<(), DataStorageError> {
        self.deletes.set(self.deletes.get() + 1);
        self.data.borrow_mut().clear();
        Ok(())
    }
}

/// Drives a future that never actually suspends (the fake completes immediately).
pub fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("test future suspended"),
    }
}
