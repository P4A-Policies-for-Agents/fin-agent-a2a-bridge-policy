// Copyright 2026 Salesforce, Inc. All rights reserved.
//! SendMessage (non-streaming). SendStreamingMessage is Task 9.
//!
//! A new task starts a Fin conversation (`/fin/start`, or `/fin/ask` in stateless mode);
//! a message carrying the `taskId` of an INPUT_REQUIRED task continues it (`/fin/reply`).
//! Unless `configuration.returnImmediately` is set, the call then waits (polling the fold
//! every `pollIntervalMs`, at most `maxBlockMs`) for Fin's webhook events to move the task
//! to INPUT_REQUIRED or a terminal state, and returns the task as it stands.

use pdk::data_storage::DataStorage;
use pdk::logger;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{bool_param, load_owned, now_ms, ok, poll_step, Reply};
use crate::a2a::error::A2aError;
use crate::a2a::route::Call;
use crate::a2a::types::{Message, Role, Task, TaskState};
use crate::config::Mode;
use crate::fin::client::{ask_request, call, parse_ack, reply_request, start_request};
use crate::fin::model::{to_hex, EventKind, FinEvent};
use crate::guard;
use crate::store::TaskHeader;
use crate::{fold, Ctx};

/// Longest accepted `messageId`; it is hashed into the task id.
const MAX_MESSAGE_ID_LEN: usize = 256;

struct Input {
    message_id: String,
    task_id: Option<String>,
    text: String,
    return_immediately: bool,
}

fn parse_input(params: &Value) -> Result<Input, A2aError> {
    let raw = params
        .get("message")
        .filter(|m| !m.is_null())
        .ok_or_else(|| A2aError::InvalidParams("message is required".into()))?;
    let message: Message = serde_json::from_value(raw.clone())
        .map_err(|_| A2aError::InvalidParams("message is not a valid A2A Message".into()))?;
    if message.role != Role::User {
        return Err(A2aError::InvalidParams("message.role must be ROLE_USER".into()));
    }
    let message_id = message.message_id.trim().to_string();
    if message_id.is_empty() || message_id.len() > MAX_MESSAGE_ID_LEN {
        return Err(A2aError::InvalidParams("message.messageId must be 1-256 characters".into()));
    }
    let task_id = message.task_id.filter(|t| !t.is_empty());
    if let (Some(t), Some(c)) = (&task_id, message.context_id.as_deref().filter(|c| !c.is_empty())) {
        // contextId == taskId for this agent; a mismatch addresses two different tasks.
        if t != c {
            return Err(A2aError::InvalidParams("message.contextId does not match message.taskId".into()));
        }
    }
    let text = message
        .parts
        .iter()
        .filter_map(|p| p.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return Err(A2aError::InvalidParams("message must contain at least one text part".into()));
    }
    let return_immediately = match params.get("configuration") {
        Some(cfg) if cfg.is_object() => bool_param(cfg, "returnImmediately")?.unwrap_or(false),
        _ => false,
    };
    Ok(Input { message_id, task_id, text, return_immediately })
}

/// Deterministic conversation id for a new task: a retried SendMessage (same caller, same
/// `messageId`) maps to the same task instead of opening a second Fin conversation.
fn mint_conversation_id(user: &str, message_id: &str) -> String {
    let mut h = Sha256::new();
    for part in [user, message_id] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    to_hex(&h.finalize())
}

fn is_settled(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::InputRequired | TaskState::Completed | TaskState::Failed | TaskState::Canceled
    )
}

/// Current task, after waiting for it to settle unless `return_immediately`.
///
/// `max_block_ms` bounds the elapsed time measured on the timer's clock from a start instant
/// taken before the first sleep, not the sum of requested steps. An iteration cap keeps the
/// loop bounded even if the clock stalls or goes backwards.
async fn settle<S: DataStorage>(ctx: &Ctx<'_, S>, header: &TaskHeader, return_immediately: bool) -> Task {
    let budget = ctx.settings.max_block_ms;
    let poll = ctx.settings.poll_interval_ms.max(1);
    let max_sleeps = budget.div_ceil(poll).saturating_add(1);
    let start = ctx.timer.now();
    let mut sleeps = 0u64;
    loop {
        let events = ctx.store.load_events(&header.task_id).await;
        let task = fold::task(header, &events, ctx.settings.escalated_state);
        let elapsed = ctx
            .timer
            .now()
            .duration_since(start)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if return_immediately || is_settled(task.status.state) || elapsed >= budget || sleeps >= max_sleeps {
            return task;
        }
        let step = poll_step(poll, elapsed, budget);
        if !ctx.timer.sleep(step).await {
            // The timer was dropped (filter shutting down): answer with what we have.
            return task;
        }
        sleeps += 1;
    }
}

async fn record_user_message<S: DataStorage>(
    ctx: &Ctx<'_, S>,
    conversation_id: &str,
    input: &Input,
    at_ms: u64,
) -> Result<(), A2aError> {
    let event = FinEvent::new(
        conversation_id,
        at_ms,
        EventKind::UserMessage { message_id: input.message_id.clone(), text: input.text.clone() },
    );
    ctx.store.append_event(&event).await.map(|_| ()).map_err(|e| {
        logger::warn!("[fin-agent-a2a-bridge] could not record user message: {e}");
        A2aError::Internal("storage unavailable".into())
    })
}

async fn follow_up<S: DataStorage>(ctx: &Ctx<'_, S>, task_id: &str, input: &Input) -> Result<TaskHeader, A2aError> {
    let header = load_owned(ctx, task_id).await?;
    if header.mode == Mode::StatelessAsk {
        return Err(A2aError::UnsupportedOperation("stateless tasks do not accept follow-up messages".into()));
    }
    let events = ctx.store.load_events(task_id).await;
    match fold::task(&header, &events, ctx.settings.escalated_state).status.state {
        TaskState::InputRequired => {}
        TaskState::Completed | TaskState::Failed | TaskState::Canceled => {
            return Err(A2aError::UnsupportedOperation("task is in a terminal state".into()))
        }
        TaskState::Submitted | TaskState::Working => {
            return Err(A2aError::UnsupportedOperation("task is not awaiting input".into()))
        }
    }
    let now = now_ms(ctx);
    let req = reply_request(task_id, ctx.user, &input.text, now, ctx.settings.response_format.as_deref());
    call(ctx.client, ctx.fin, ctx.settings, &req).await.map_err(|e| e.to_a2a())?;
    record_user_message(ctx, task_id, input, now).await?;
    Ok(header)
}

async fn start<S: DataStorage>(ctx: &Ctx<'_, S>, input: &Input) -> Result<TaskHeader, A2aError> {
    let minted = mint_conversation_id(ctx.user, &input.message_id);
    if let Some(existing) = ctx.store.load_header(&minted).await {
        // A retry of a SendMessage that already started this task: no second Fin call.
        // The id hashes the caller, so another user's header cannot sit at this key.
        return if existing.user_id == ctx.user { Ok(existing) } else { Err(A2aError::TaskNotFound) };
    }
    let now = now_ms(ctx);
    if !guard::allow_new_conversation(ctx.store, ctx.settings, ctx.user, now).await {
        return Err(A2aError::RateLimited { retry_after_s: Some(guard::retry_after_s(now)) });
    }
    let mode = ctx.settings.mode;
    let fmt = ctx.settings.response_format.as_deref();
    let req = match mode {
        Mode::Conversation => start_request(&minted, ctx.user, &input.text, now, fmt),
        Mode::StatelessAsk => ask_request(&minted, ctx.user, &input.text, now, fmt),
    };
    let body = call(ctx.client, ctx.fin, ctx.settings, &req).await.map_err(|e| e.to_a2a())?;
    let conversation_id = match parse_ack(&body) {
        Ok(ack) => ack.conversation_id,
        Err(e) => {
            // Fin accepted the call (2xx) but the ack is not as documented. The request
            // carried `minted` as its conversation_id, so keep tracking the task under it.
            logger::warn!("[fin-agent-a2a-bridge] {e}; tracking the task under the minted conversation id");
            minted
        }
    };
    let header = TaskHeader { task_id: conversation_id, user_id: ctx.user.to_string(), created_at_ms: now, mode };
    ctx.store.put_header(&header).await.map_err(|e| {
        logger::warn!("[fin-agent-a2a-bridge] could not store task header: {e}");
        A2aError::Internal("storage unavailable".into())
    })?;
    record_user_message(ctx, &header.task_id, input, now).await?;
    Ok(header)
}

/// SendMessage: returns `{"task": Task}` (the `SendMessageResponse` oneof).
pub async fn handle<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let input = parse_input(&call.params)?;
    let header = match &input.task_id {
        Some(task_id) => follow_up(ctx, task_id, &input).await?,
        None => start(ctx, &input).await?,
    };
    let task = settle(ctx, &header, input.return_immediately).await;
    Ok(ok(&call, json!({ "task": task })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(message: Value) -> Value {
        json!({ "message": message })
    }

    fn user_msg() -> Value {
        json!({"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "hello"}, {"text": "there"}]})
    }

    #[test]
    fn parses_text_parts_and_configuration() {
        let mut p = params(user_msg());
        p["configuration"] = json!({"returnImmediately": true});
        let i = parse_input(&p).unwrap();
        assert_eq!(i.text, "hello\nthere");
        assert_eq!(i.message_id, "m1");
        assert!(i.return_immediately && i.task_id.is_none());
    }

    #[test]
    fn rejects_bad_messages() {
        let cases = [
            json!({}),
            params(json!({"messageId": "m1", "role": "ROLE_AGENT", "parts": [{"text": "x"}]})),
            params(json!({"messageId": "", "role": "ROLE_USER", "parts": [{"text": "x"}]})),
            params(json!({"messageId": "m1", "role": "ROLE_USER", "parts": [{"url": "https://x"}]})),
            params(json!({"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "x"}], "taskId": "a", "contextId": "b"})),
            params(json!("not a message")),
        ];
        for p in cases {
            assert!(matches!(parse_input(&p), Err(A2aError::InvalidParams(_))), "{p}");
        }
    }

    #[test]
    fn minted_id_is_deterministic_and_separates_fields() {
        assert_eq!(mint_conversation_id("u", "m"), mint_conversation_id("u", "m"));
        assert_ne!(mint_conversation_id("u", "m"), mint_conversation_id("v", "m"));
        assert_ne!(mint_conversation_id("ab", "c"), mint_conversation_id("a", "bc"));
        assert_eq!(mint_conversation_id("u", "m").len(), 64);
    }
}
