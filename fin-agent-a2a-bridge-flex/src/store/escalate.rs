// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Idempotency claim for a user-only escalation (`/fin/escalate` with `user`, no task).
//!
//! That call names no conversation, so Fin picks the conversation id and the retry key (the
//! minted id) is unknown to Fin. The claim record is the alias from the minted id to Fin's id:
//!
//! - `pod:{r}:esc:{minted}` is written only by replica `r`. The first write is `Absent` (the
//!   single-initiator claim); later writes of the same key are plain `Always` puts
//!   (`Done`/`Failed`) or a `Cas` re-claim of the replica's own `Failed`/stale record. Nothing
//!   is ever deleted (gossip tombstones), the storage TTL cleans up.
//! - States: `Claimed` (Fin call in flight), `Done` (carries Fin's conversation id),
//!   `Failed` (the call did not yield a task: a retry may call Fin again).
//! - Readers fan out over all replicas: any `Done` wins; else a fresh `Claimed` means a call
//!   is in flight (the retry is refused); else the retry claims again.
//! - A `Claimed` record older than [`CLAIM_STALE_MS`] is treated as abandoned (the replica died
//!   mid-call). Re-claiming it can escalate twice if the first call had in fact succeeded; that
//!   window is the price of not blocking retries until the storage TTL.

use pdk::data_storage::{DataStorage, StoreMode};
use serde::{Deserialize, Serialize};

use super::registry::{Store, StoreError};

/// A claim older than this (well above the 10 s Fin call timeout) is abandoned.
pub const CLAIM_STALE_MS: u64 = 30_000;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaimState {
    Claimed,
    Done,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EscalationClaim {
    pub state: ClaimState,
    /// Fin's conversation id, set once `state` is `Done`.
    pub fin_id: Option<String>,
    /// When the claim was made; the task's creation time and the base of its event times.
    pub at_ms: u64,
}

/// Result of [`Store::claim_escalation`].
#[derive(Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// This call owns the escalation and must call Fin.
    Won,
    /// A previous call already produced the task (`fin_id`, `at_ms`).
    Done { fin_id: String, at_ms: u64 },
    /// Another call is in flight.
    InProgress,
}

impl<S: DataStorage> Store<'_, S> {
    fn esc_suffix(minted: &str) -> String {
        format!("esc:{minted}")
    }

    /// Claims the escalation for `minted` (see the module docs).
    pub async fn claim_escalation(&self, minted: &str, now_ms: u64) -> Result<ClaimOutcome, StoreError> {
        let suffix = Self::esc_suffix(minted);
        let mut in_flight = false;
        for r in self.replicas().await {
            let Some(c) = self.get_lenient::<EscalationClaim>(&self.key(&r, &suffix)).await else { continue };
            match (c.state, c.fin_id) {
                (ClaimState::Done, Some(fin_id)) => return Ok(ClaimOutcome::Done { fin_id, at_ms: c.at_ms }),
                (ClaimState::Claimed, _) if now_ms.saturating_sub(c.at_ms) < CLAIM_STALE_MS => in_flight = true,
                _ => {}
            }
        }
        if in_flight {
            return Ok(ClaimOutcome::InProgress);
        }
        let own = self.own_key(&suffix);
        let mode = match self.get_at::<EscalationClaim>(&own).await {
            Ok(Some((_, version))) => StoreMode::Cas(version),
            // A corrupt own record is replaced by an unconditional write.
            Err(StoreError::Codec(_)) => StoreMode::Always,
            Ok(None) => StoreMode::Absent,
            Err(e) => return Err(e),
        };
        let claim = EscalationClaim { state: ClaimState::Claimed, fin_id: None, at_ms: now_ms };
        match self.put(&own, &mode, &claim).await {
            Ok(()) => Ok(ClaimOutcome::Won),
            Err(StoreError::CasConflict) => Ok(ClaimOutcome::InProgress),
            Err(e) => Err(e),
        }
    }

    /// Records Fin's conversation id for the claim made at `at_ms`.
    pub async fn finish_escalation(&self, minted: &str, fin_id: &str, at_ms: u64) -> Result<(), StoreError> {
        let claim = EscalationClaim { state: ClaimState::Done, fin_id: Some(fin_id.to_string()), at_ms };
        self.put(&self.own_key(&Self::esc_suffix(minted)), &StoreMode::Always, &claim).await
    }

    /// Releases the claim after a failed attempt so a retry can proceed.
    pub async fn release_escalation(&self, minted: &str, at_ms: u64) -> Result<(), StoreError> {
        let claim = EscalationClaim { state: ClaimState::Failed, fin_id: None, at_ms };
        self.put(&self.own_key(&Self::esc_suffix(minted)), &StoreMode::Always, &claim).await
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    fn done(fin: &str, at: u64) -> ClaimOutcome {
        ClaimOutcome::Done { fin_id: fin.into(), at_ms: at }
    }

    #[test]
    fn claim_then_retry_is_refused_until_done_then_returns_fin_id() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            assert_eq!(a.claim_escalation("m", 1_000).await.unwrap(), ClaimOutcome::Won);
            // In flight, on this and on another replica.
            assert_eq!(a.claim_escalation("m", 2_000).await.unwrap(), ClaimOutcome::InProgress);
            assert_eq!(b.claim_escalation("m", 2_000).await.unwrap(), ClaimOutcome::InProgress);
            a.finish_escalation("m", "fin-1", 1_000).await.unwrap();
            assert_eq!(a.claim_escalation("m", 3_000).await.unwrap(), done("fin-1", 1_000));
            assert_eq!(b.claim_escalation("m", 3_000).await.unwrap(), done("fin-1", 1_000));
            // Another key is independent.
            assert_eq!(b.claim_escalation("other", 3_000).await.unwrap(), ClaimOutcome::Won);
        });
    }

    #[test]
    fn released_and_stale_claims_can_be_reclaimed() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(async {
            assert_eq!(a.claim_escalation("m", 1_000).await.unwrap(), ClaimOutcome::Won);
            a.release_escalation("m", 1_000).await.unwrap();
            assert_eq!(a.claim_escalation("m", 1_500).await.unwrap(), ClaimOutcome::Won, "released: Cas re-claim");
            // Abandoned (no finish, no release): stale after CLAIM_STALE_MS.
            assert_eq!(a.claim_escalation("m", 1_500 + CLAIM_STALE_MS - 1).await.unwrap(), ClaimOutcome::InProgress);
            assert_eq!(a.claim_escalation("m", 1_500 + CLAIM_STALE_MS).await.unwrap(), ClaimOutcome::Won);
        });
    }

    #[test]
    fn writes_are_own_key_only_and_never_delete() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.unwrap();
            b.register_replica().await.unwrap();
            a.claim_escalation("m", 1).await.unwrap();
            a.release_escalation("m", 1).await.unwrap();
            // Another replica re-claims on ITS key; a's Failed record stays.
            assert_eq!(b.claim_escalation("m", 2).await.unwrap(), ClaimOutcome::Won);
            b.finish_escalation("m", "fin-9", 2).await.unwrap();
            assert_eq!(a.claim_escalation("m", 3).await.unwrap(), done("fin-9", 2));
        });
        let escs: Vec<String> = fake.writes.borrow().iter().filter(|k| k.contains(":esc:")).cloned().collect();
        assert_eq!(escs, ["pod:a:esc:m", "pod:a:esc:m", "pod:b:esc:m", "pod:b:esc:m"]);
        assert_eq!(fake.deletes.get(), 0);
    }

    #[test]
    fn corrupt_own_record_is_replaced_and_foreign_corrupt_is_ignored() {
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        fake.plant("pod:a:esc:m", "not json");
        assert_eq!(block_on(a.claim_escalation("m", 1)).unwrap(), ClaimOutcome::Won);

        // A corrupt record on another replica's key is ignored.
        let fake = FakeStorage::default();
        let a = Store::new(&fake, "a");
        block_on(a.register_replica()).unwrap();
        block_on(Store::new(&fake, "b").register_replica()).unwrap();
        fake.plant("pod:b:esc:m", "not json");
        assert_eq!(block_on(a.claim_escalation("m", 1)).unwrap(), ClaimOutcome::Won);
    }
}
