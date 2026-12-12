// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Request guards: body-size caps and per-user rate limiting.

use pdk::data_storage::DataStorage;
use pdk::logger;

use crate::config::Settings;
use crate::store::Store;

/// Largest A2A request body accepted; larger bodies are rejected before parsing.
pub const MAX_A2A_BODY_BYTES: usize = 1 << 20;

const HOUR_MS: u64 = 3_600_000;

fn counter_name(user: &str, now_ms: u64) -> String {
    format!("conv:{user}:{}", now_ms / HOUR_MS)
}

/// Seconds until the current fixed one-hour window closes (at least 1).
pub fn retry_after_s(now_ms: u64) -> u32 {
    let left_ms = HOUR_MS - now_ms % HOUR_MS;
    u32::try_from(left_ms.div_ceil(1_000)).unwrap_or(u32::MAX).max(1)
}

/// True when `user` may start one more conversation in the current hour; counts it if so.
///
/// Off when `maxNewConvPerUserHour` is `0`. The count is the sum of per-replica counters
/// (`pod:{r}:cnt:conv:{user}:{hour}`), so it is best-effort: replicas can briefly
/// under-count each other until gossip converges. Storage errors fail open (with a
/// warning): the cap protects Fin quota, not a security boundary.
pub async fn allow_new_conversation<S: DataStorage>(
    store: &Store<'_, S>,
    settings: &Settings,
    user: &str,
    now_ms: u64,
) -> bool {
    let cap = settings.max_new_conv_per_user_hour;
    if cap == 0 {
        return true;
    }
    let name = counter_name(user, now_ms);
    if store.sum_counter(&name).await >= cap {
        return false;
    }
    if let Err(e) = store.bump_counter(&name).await {
        logger::warn!("[fin-agent-a2a-bridge] conversation counter not updated: {e}");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_counts_to_the_window_end() {
        assert_eq!(retry_after_s(0), 3_600);
        assert_eq!(retry_after_s(HOUR_MS - 1), 1);
        assert_eq!(retry_after_s(HOUR_MS - 1_500), 2);
        assert_eq!(retry_after_s(HOUR_MS + 600_000), 3_000);
    }

    #[test]
    fn counter_is_per_user_and_hour() {
        assert_eq!(counter_name("u", 0), "conv:u:0");
        assert_eq!(counter_name("u", HOUR_MS * 5 + 3), "conv:u:5");
    }
}
