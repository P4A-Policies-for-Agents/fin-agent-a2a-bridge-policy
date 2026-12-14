// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Per-replica event lists and task headers.
//!
//! Keys written by this replica: `pod:{r}:ev:{conv}`, `pod:{r}:task:{id}`,
//! `pod:{r}:user:{user}`. Reads fan out over every registered replica.

use std::cell::Cell;

use pdk::data_storage::{DataStorage, StoreMode};
use serde::{Deserialize, Serialize};

use super::registry::{Store, StoreError};
use crate::config::Mode;
use crate::fin::model::FinEvent;

/// Most events one replica keeps for one conversation. An append past it is refused with
/// [`StoreError::Full`], which bounds the size of the list every read deserialises.
pub const MAX_EVENTS_PER_TASK: usize = 500;

/// Most task ids one replica indexes per user. Creating a task at the cap drops the oldest
/// id from the index: that task still exists (GetTask works) but `ListTasks` no longer lists it.
pub const MAX_TASKS_PER_USER: usize = 200;

/// Immutable per-task metadata, written once at task creation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TaskHeader {
    pub task_id: String,
    pub user_id: String,
    pub created_at_ms: u64,
    pub mode: Mode,
}

impl<S: DataStorage> Store<'_, S> {
    /// Appends `event` to this replica's list for its conversation.
    /// `Ok(true)` when newly appended, `Ok(false)` when this replica already holds the id,
    /// `Err(StoreError::Full)` when the list already holds [`MAX_EVENTS_PER_TASK`] events.
    pub async fn append_event(&self, event: &FinEvent) -> Result<bool, StoreError> {
        let key = self.own_key(&format!("ev:{}", event.conversation_id));
        let full = Cell::new(false);
        let appended = self
            .modify::<Vec<FinEvent>, _>(&key, |list| {
                full.set(false);
                if list.iter().any(|e| e.id == event.id) {
                    false
                } else if list.len() >= MAX_EVENTS_PER_TASK {
                    full.set(true);
                    false
                } else {
                    list.push(event.clone());
                    true
                }
            })
            .await?;
        if full.get() {
            return Err(StoreError::Full);
        }
        Ok(appended)
    }

    /// Records that this replica has seen webhook event `event_id` (`Absent` write on
    /// `pod:{r}:seen:{eventId}`). `Ok(true)` the first time, `Ok(false)` on a redelivery.
    ///
    /// The store never deletes, so the marker lives until the storage TTL expires it; a
    /// redelivery after that window is treated as new (the own-list dedupe in
    /// [`Store::append_event`] still stops a duplicate append while the event list lives).
    /// Per replica: a redelivery that lands on another replica is first-seen there.
    pub async fn mark_seen(&self, event_id: &str) -> Result<bool, StoreError> {
        let key = self.own_key(&format!("seen:{event_id}"));
        match self.put(&key, &StoreMode::Absent, &1u8).await {
            Ok(()) => Ok(true),
            Err(StoreError::CasConflict) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// All known events of a conversation across replicas, de-duped by id, oldest first.
    /// Unreadable replicas are skipped; an unknown conversation yields an empty list.
    pub async fn load_events(&self, conversation_id: &str) -> Vec<FinEvent> {
        let mut out: Vec<FinEvent> = Vec::new();
        for r in self.replicas().await {
            let key = self.key(&r, &format!("ev:{conversation_id}"));
            if let Some(list) = self.get_lenient::<Vec<FinEvent>>(&key).await {
                for e in list {
                    if !out.iter().any(|x| x.id == e.id) {
                        out.push(e);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Indexes the task under its user (idempotent), then writes the header with `Absent`:
    /// `Ok(true)` if written, `Ok(false)` if it already existed on this replica.
    ///
    /// Index first: if the header write fails after the index write, a retry re-runs both
    /// safely (the index is a set, the header is `Absent`). The reverse order could leave a
    /// header that no `ListTasks` ever finds. An index entry without a header is harmless:
    /// readers skip ids whose header they cannot load.
    pub async fn put_header(&self, header: &TaskHeader) -> Result<bool, StoreError> {
        let ukey = self.own_key(&format!("user:{}", header.user_id));
        self.modify::<Vec<String>, _>(&ukey, |ids| {
            if ids.contains(&header.task_id) {
                false
            } else {
                if ids.len() >= MAX_TASKS_PER_USER {
                    let excess = ids.len() + 1 - MAX_TASKS_PER_USER;
                    ids.drain(..excess);
                }
                ids.push(header.task_id.clone());
                true
            }
        })
        .await?;
        let key = self.own_key(&format!("task:{}", header.task_id));
        match self.put(&key, &StoreMode::Absent, header).await {
            Ok(()) => Ok(true),
            Err(StoreError::CasConflict) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// First header found for `task_id`, own replica first. Failures are treated as absent.
    pub async fn load_header(&self, task_id: &str) -> Option<TaskHeader> {
        for r in self.replicas().await {
            let key = self.key(&r, &format!("task:{task_id}"));
            if let Some(h) = self.get_lenient::<TaskHeader>(&key).await {
                return Some(h);
            }
        }
        None
    }

    /// Union of the user's task ids across replicas, de-duped: replica by replica (own
    /// first), each replica's ids newest first. Only ids are read, so a caller can page over
    /// them before loading any header or event list.
    pub async fn list_task_ids_by_user(&self, user: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for r in self.replicas().await {
            let key = self.key(&r, &format!("user:{user}"));
            if let Some(ids) = self.get_lenient::<Vec<String>>(&key).await {
                for id in ids.into_iter().rev() {
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::fin::model::EventKind;

    fn ev(conv: &str, at: u64, _tag: &str) -> FinEvent {
        FinEvent::new(conv, at, EventKind::Canceled)
    }

    fn header(id: &str, user: &str) -> TaskHeader {
        TaskHeader { task_id: id.into(), user_id: user.into(), created_at_ms: 5, mode: Mode::Conversation }
    }

    #[test]
    fn event_written_on_a_visible_from_b() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            let e = FinEvent::new("c1", 10, EventKind::Canceled);
            assert!(a.append_event(&e).await.unwrap());
            assert_eq!(b.load_events("c1").await, vec![e]);
        });
    }

    #[test]
    fn duplicate_event_id_not_double_counted() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            let e = FinEvent::new("c1", 10, EventKind::Canceled);
            assert!(a.append_event(&e).await.unwrap());
            assert!(!a.append_event(&e).await.unwrap());
            assert!(b.append_event(&e).await.unwrap()); // first seen on b's own list
            assert_eq!(a.load_events("c1").await.len(), 1);
        });
    }

    #[test]
    fn append_refused_at_event_cap() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            for at in 0..MAX_EVENTS_PER_TASK as u64 {
                assert!(a.append_event(&ev("c1", at, "x")).await.unwrap());
            }
            let over = ev("c1", 10_000, "x");
            assert!(matches!(a.append_event(&over).await, Err(StoreError::Full)));
            // A duplicate of a stored event is still a no-op, not an error.
            assert!(!a.append_event(&ev("c1", 0, "x")).await.unwrap());
            assert_eq!(a.load_events("c1").await.len(), MAX_EVENTS_PER_TASK);
            // Another conversation is unaffected.
            assert!(a.append_event(&ev("c2", 1, "x")).await.unwrap());
        });
    }

    #[test]
    fn append_retries_on_cas_mismatch() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        fake.fail_next_write.set(true);
        let e = FinEvent::new("c1", 10, EventKind::Canceled);
        assert!(block_on(a.append_event(&e)).unwrap());
        assert_eq!(fake.attempts.get(), 2);
        assert_eq!(block_on(a.load_events("c1")), vec![e]);
    }

    #[test]
    fn unknown_conversation_returns_empty_not_error() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        assert!(block_on(a.load_events("nope")).is_empty());
        assert!(block_on(a.load_header("nope")).is_none());
        assert!(block_on(a.list_task_ids_by_user("nobody")).is_empty());
    }

    #[test]
    fn bad_data_on_other_replica_is_skipped() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            fake.plant("replica-registry", "[\"b\"]");
            fake.plant("pod:b:ev:c1", "not json");
            fake.plant("pod:b:task:t1", "{{");
            let e = FinEvent::new("c1", 10, EventKind::Canceled);
            a.append_event(&e).await.unwrap();
            assert_eq!(a.load_events("c1").await, vec![e]);
            assert!(a.load_header("t1").await.is_none());
        });
    }

    #[test]
    fn load_events_sorted_by_created_at_across_replicas() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            let late = FinEvent::new("c1", 30, EventKind::Canceled);
            let early = FinEvent::new("c1", 10, EventKind::CsatRequested);
            let mid = FinEvent::new("c1", 20, EventKind::Canceled);
            a.append_event(&late).await.unwrap();
            b.append_event(&early).await.unwrap();
            a.append_event(&mid).await.unwrap();
            let got: Vec<u64> = a.load_events("c1").await.iter().map(|e| e.created_at_ms).collect();
            assert_eq!(got, vec![10, 20, 30]);
        });
    }

    #[test]
    fn header_absent_semantics_and_cross_replica_reads() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            assert!(a.put_header(&header("t1", "u")).await.unwrap());
            assert!(!a.put_header(&header("t1", "u")).await.unwrap());
            assert!(b.put_header(&header("t2", "u")).await.unwrap());
            assert_eq!(b.load_header("t1").await, Some(header("t1", "u")));
            assert_eq!(a.list_task_ids_by_user("u").await, vec!["t1".to_string(), "t2".to_string()]);
            assert_eq!(b.list_task_ids_by_user("u").await, vec!["t2".to_string(), "t1".to_string()]);
        });
    }

    #[test]
    fn user_index_capped_newest_first() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            for i in 0..MAX_TASKS_PER_USER + 3 {
                assert!(a.put_header(&header(&format!("t{i}"), "u")).await.unwrap());
            }
            let ids = a.list_task_ids_by_user("u").await;
            assert_eq!(ids.len(), MAX_TASKS_PER_USER);
            assert_eq!(ids[0], format!("t{}", MAX_TASKS_PER_USER + 2), "newest first");
            assert_eq!(ids[MAX_TASKS_PER_USER - 1], "t3", "the three oldest were dropped");
            // A dropped task keeps its header.
            assert!(a.load_header("t0").await.is_some());
        });
    }

    #[test]
    fn replica_only_writes_own_keys() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            a.register_replica().await.unwrap();
            a.append_event(&ev("c1", 1, "x")).await.unwrap();
            a.put_header(&header("t1", "u")).await.unwrap();
            super::super::push::upsert(&a, "t1", "cfg", serde_json::json!({"url": "https://x"}), 3)
                .await
                .unwrap();
            super::super::push::tombstone(&a, "t1", "cfg", 4).await.unwrap();
        });
        let writes = fake.writes.borrow();
        assert!(!writes.is_empty());
        for k in writes.iter() {
            assert!(k == "replica-registry" || k.starts_with("pod:a:"), "foreign write: {k}");
        }
    }

    #[test]
    fn no_delete_calls() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            a.register_replica().await.unwrap();
            a.append_event(&ev("c1", 1, "x")).await.unwrap();
            a.put_header(&header("t1", "u")).await.unwrap();
            super::super::push::upsert(&a, "t1", "cfg", serde_json::json!(1), 3).await.unwrap();
            super::super::push::tombstone(&a, "t1", "cfg", 4).await.unwrap();
        });
        assert_eq!(fake.deletes.get(), 0);
    }
}
