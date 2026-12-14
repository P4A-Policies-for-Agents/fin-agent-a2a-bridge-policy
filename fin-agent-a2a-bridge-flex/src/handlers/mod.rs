// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Request handlers, one module per A2A operation family.
//!
//! Every handler takes `(&Ctx, Call)` and returns `Result<Reply, A2aError>`; the dispatcher
//! in `lib.rs` renders errors for the request's binding.

pub mod card; // Agent Card and extended card
pub mod push; // push notification configs and delivery
pub mod send;
pub mod stream; // buffered SSE for SendStreamingMessage and SubscribeToTask
pub mod tasks;
pub mod webhook; // Fin webhook ingestion

use std::time::{Duration, UNIX_EPOCH};

use pdk::data_storage::DataStorage;
use serde_json::{json, Value};

use crate::a2a::error::{A2aError, Rendered};
use crate::a2a::route::{Binding, Call};
use crate::store::registry::StoreError;
use crate::store::{Store, TaskHeader};
use crate::Ctx;

/// Longest task id or push config id accepted on read paths. Minted ids are 64 hex chars and
/// Fin ids are numeric; ids become storage keys, so anything longer is refused up front.
pub const MAX_ID_LEN: usize = 128;

/// A successful handler result.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// A complete JSON response, already shaped for the request's binding.
    Json(Rendered),
    /// A buffered `text/event-stream` body.
    Sse(String),
}

/// Success response: JSON-RPC wraps `result` in the envelope (HTTP 200); HTTP+JSON returns
/// it as the body.
pub fn ok(call: &Call, result: Value) -> Reply {
    let body = match call.binding {
        Binding::JsonRpc => json!({
            "jsonrpc": "2.0",
            "id": call.rpc_id.clone().unwrap_or(Value::Null),
            "result": result,
        }),
        Binding::HttpJson => result,
    };
    Reply::Json(Rendered { status: 200, content_type: "application/json", body: body.to_string() })
}

/// Maps a failed event append for a caller's request. A task at its event cap is the
/// caller's limit (`InvalidParams`, as for push records); anything else is a storage fault.
pub(crate) fn append_error(what: &str, e: StoreError) -> A2aError {
    pdk::logger::warn!("[fin-agent-a2a-bridge] could not record {what}: {e}");
    match e {
        StoreError::Full => A2aError::InvalidParams("task has reached its event limit".into()),
        _ => A2aError::Internal("storage unavailable".into()),
    }
}

/// Current time in Unix milliseconds from the PDK clock.
pub fn now_ms<S: DataStorage>(ctx: &Ctx<'_, S>) -> u64 {
    ctx.timer
        .now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The task's header when it exists and belongs to the caller.
///
/// An unknown id and another user's task both yield `TaskNotFound`, so a caller cannot
/// probe for the existence of tasks it does not own. This is where a missing header is
/// distinguished from "no events yet": no header means no task; a header with an empty
/// event list is a SUBMITTED task.
pub async fn load_owned<S: DataStorage>(ctx: &Ctx<'_, S>, task_id: &str) -> Result<TaskHeader, A2aError> {
    owned_header(ctx.store, ctx.user, task_id).await
}

/// [`load_owned`] over a bare store and user, for logic tested without a request context.
pub async fn owned_header<S: DataStorage>(store: &Store<'_, S>, user: &str, task_id: &str) -> Result<TaskHeader, A2aError> {
    if task_id.len() > MAX_ID_LEN {
        return Err(A2aError::InvalidParams("id is too long".into()));
    }
    match store.load_header(task_id).await {
        Some(h) if h.user_id == user => Ok(h),
        _ => Err(A2aError::TaskNotFound),
    }
}

/// Unsigned integer parameter that may arrive as a JSON number or, from an HTTP+JSON query
/// string, as a decimal string.
pub fn uint_param(params: &Value, key: &str) -> Result<Option<u64>, A2aError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| A2aError::InvalidParams(format!("{key} must be a non-negative integer"))),
        Some(Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| A2aError::InvalidParams(format!("{key} must be a non-negative integer"))),
        Some(_) => Err(A2aError::InvalidParams(format!("{key} must be a non-negative integer"))),
    }
}

/// Boolean parameter that may arrive as a JSON bool or as `"true"`/`"false"`.
pub fn bool_param(params: &Value, key: &str) -> Result<Option<bool>, A2aError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => Ok(Some(true)),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => Ok(Some(false)),
        Some(_) => Err(A2aError::InvalidParams(format!("{key} must be a boolean"))),
    }
}

/// Keeps only the most recent `n` history messages when `historyLength` is set.
pub fn trim_history(task: &mut crate::a2a::types::Task, history_length: Option<u64>) {
    if let Some(n) = history_length {
        let n = usize::try_from(n).unwrap_or(usize::MAX);
        let len = task.history.len();
        if len > n {
            task.history.drain(..len - n);
        }
    }
}

/// Sleep step for a wait loop: the poll interval, capped by what is left of the budget.
pub fn poll_step(poll_ms: u64, waited_ms: u64, budget_ms: u64) -> Duration {
    Duration::from_millis(poll_ms.min(budget_ms.saturating_sub(waited_ms)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uint_param_accepts_numbers_and_strings() {
        let p = json!({"a": 3, "b": "7", "c": -1, "d": "x", "e": true});
        assert_eq!(uint_param(&p, "a").unwrap(), Some(3));
        assert_eq!(uint_param(&p, "b").unwrap(), Some(7));
        assert_eq!(uint_param(&p, "z").unwrap(), None);
        for k in ["c", "d", "e"] {
            assert!(matches!(uint_param(&p, k), Err(A2aError::InvalidParams(_))), "{k}");
        }
    }

    #[test]
    fn overlong_task_id_is_invalid_params_not_a_storage_lookup() {
        use crate::store::testutil::{block_on, FakeStorage};
        let fake = FakeStorage::default();
        let store = Store::new(&fake, "a");
        let long = "x".repeat(MAX_ID_LEN + 1);
        let r = block_on(owned_header(&store, "alice", &long));
        assert!(matches!(r, Err(A2aError::InvalidParams(_))), "{r:?}");
        assert_eq!(fake.attempts.get(), 0, "rejected before any storage read");
        let ok_len = "x".repeat(MAX_ID_LEN);
        assert!(matches!(block_on(owned_header(&store, "alice", &ok_len)), Err(A2aError::TaskNotFound)));
    }

    #[test]
    fn poll_step_is_capped_by_budget() {
        assert_eq!(poll_step(500, 0, 2_000), Duration::from_millis(500));
        assert_eq!(poll_step(500, 1_800, 2_000), Duration::from_millis(200));
        assert_eq!(poll_step(500, 2_500, 2_000), Duration::ZERO);
    }
}
