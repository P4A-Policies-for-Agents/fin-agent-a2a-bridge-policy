// Copyright 2026 Salesforce, Inc. All rights reserved.
//! SendMessage. `submit` is shared with SendStreamingMessage (`stream.rs`).
//!
//! The skill is chosen by `message.metadata.skillId`: `ask` (the default), `escalate`, or
//! `run_procedure_<id>`; anything else is `InvalidParams`.
//!
//! `ask`: a new task starts a Fin conversation (`/fin/start`, or `/fin/ask` in stateless
//! mode); a message carrying the `taskId` of an INPUT_REQUIRED task continues it (`/fin/reply`).
//! `run_procedure_<id>`: runs the procedure in the task's conversation (INPUT_REQUIRED task) or
//! in a new one. `escalate`: hands the task's conversation (or, without a task, the caller's
//! user) to a human; the task then shows the state `escalatedState` maps `escalated` to.
//! Every skill that names a `taskId` goes through `load_owned`.
//! Unless `configuration.returnImmediately` is set, the call then waits (polling the fold
//! every `pollIntervalMs`, at most `maxBlockMs`) for Fin's webhook events to move the task
//! to INPUT_REQUIRED or a terminal state, and returns the task as it stands.

use pdk::data_storage::DataStorage;
use pdk::logger;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{append_error, bool_param, load_owned, now_ms, ok, poll_step, Reply};
use crate::a2a::error::A2aError;
use crate::a2a::route::Call;
use crate::a2a::types::{Message, Role, Task, TaskState};
use crate::config::Mode;
use crate::fin::capabilities::procedure_from_skill;
use crate::fin::client::{
    ask_request, call, escalate_request, parse_ack, parse_conversation_id, procedure_request, reply_request, start_request, EscalateTarget, FinRequest,
};
use crate::fin::model::{to_hex, EventKind, FinEvent, FinStatus};
use crate::guard;
use crate::store::escalate::ClaimOutcome;
use crate::store::{Store, TaskHeader};
use crate::{fold, Ctx};

/// Longest accepted `messageId`; it is hashed into the task id.
const MAX_MESSAGE_ID_LEN: usize = 256;

/// What a SendMessage asks Fin to do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Skill {
    Ask,
    Escalate,
    /// A Fin procedure id that passed the card's sanitizer.
    Procedure(String),
}

const BAD_SKILL: &str = "message.metadata.skillId must be ask, escalate or run_procedure_<id>";
const BAD_PROCEDURE: &str = "message.metadata.skillId has an invalid procedure id";

/// `message.metadata.skillId`: absent (or null) is `ask`; otherwise exactly `ask`, `escalate`
/// or `run_procedure_<id>` with an id the Agent Card could have advertised. The messages are
/// fixed: the caller's value is never echoed.
fn parse_skill(metadata: Option<&Value>) -> Result<Skill, A2aError> {
    let Some(raw) = metadata.and_then(|m| m.get("skillId")).filter(|v| !v.is_null()) else {
        return Ok(Skill::Ask);
    };
    match raw.as_str() {
        Some("ask") => Ok(Skill::Ask),
        Some("escalate") => Ok(Skill::Escalate),
        Some(s) if s.starts_with(crate::fin::capabilities::PROCEDURE_SKILL_PREFIX) => procedure_from_skill(s)
            .map(|id| Skill::Procedure(id.to_string()))
            .ok_or_else(|| A2aError::InvalidParams(BAD_PROCEDURE.into())),
        _ => Err(A2aError::InvalidParams(BAD_SKILL.into())),
    }
}

pub(super) struct Input {
    skill: Skill,
    message_id: String,
    task_id: Option<String>,
    text: String,
    pub(super) return_immediately: bool,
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
    let skill = parse_skill(message.metadata.as_ref())?;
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
    Ok(Input { skill, message_id, task_id, text, return_immediately })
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

pub(super) fn is_settled(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::InputRequired | TaskState::Completed | TaskState::Failed | TaskState::Canceled
    )
}

/// Current task, after waiting for it to settle unless `return_immediately`.
async fn settle<S: DataStorage>(ctx: &Ctx<'_, S>, header: &TaskHeader, return_immediately: bool) -> Task {
    let budget = if return_immediately { 0 } else { ctx.settings.max_block_ms };
    wait_settled(ctx, header, budget).await
}

/// Current task, after waiting up to `budget_ms` for it to settle (INPUT_REQUIRED or a
/// terminal state). A zero budget returns the task as it stands.
///
/// `budget_ms` bounds the elapsed time measured on the timer's clock from a start instant
/// taken before the first sleep, not the sum of requested steps. An iteration cap keeps the
/// loop bounded even if the clock stalls or goes backwards.
pub(super) async fn wait_settled<S: DataStorage>(ctx: &Ctx<'_, S>, header: &TaskHeader, budget_ms: u64) -> Task {
    let budget = budget_ms;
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
        if budget == 0 || is_settled(task.status.state) || elapsed >= budget || sleeps >= max_sleeps {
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
    ctx.store.append_event(&event).await.map(|_| ()).map_err(|e| append_error("user message", e))
}

/// Which states of an existing task a skill may act on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Only INPUT_REQUIRED (a reply or a procedure run continues a paused conversation).
    AwaitingInput,
    /// Any non-terminal state (an escalation may interrupt a running conversation).
    NotTerminal,
}

/// The caller's own task, checked against `gate`. Another user's task is `TaskNotFound`.
async fn existing<S: DataStorage>(ctx: &Ctx<'_, S>, task_id: &str, gate: Gate) -> Result<TaskHeader, A2aError> {
    let header = load_owned(ctx, task_id).await?;
    if header.mode == Mode::StatelessAsk {
        return Err(A2aError::UnsupportedOperation("stateless tasks do not accept follow-up messages".into()));
    }
    let events = ctx.store.load_events(task_id).await;
    match fold::task(&header, &events, ctx.settings.escalated_state).status.state {
        TaskState::InputRequired => {}
        TaskState::Submitted | TaskState::Working if gate == Gate::NotTerminal => {}
        TaskState::Completed | TaskState::Failed | TaskState::Canceled => {
            return Err(A2aError::UnsupportedOperation("task is in a terminal state".into()))
        }
        TaskState::Submitted | TaskState::Working => {
            return Err(A2aError::UnsupportedOperation("task is not awaiting input".into()))
        }
    }
    Ok(header)
}

/// The caller's task when it already holds a user message with this `messageId`: a retried
/// follow-up or procedure message, answered with the task as it stands and no second Fin call.
async fn already_sent<S: DataStorage>(ctx: &Ctx<'_, S>, task_id: &str, input: &Input) -> Result<Option<TaskHeader>, A2aError> {
    let header = load_owned(ctx, task_id).await?;
    let sent = ctx.store.load_events(task_id).await.iter().any(|e| {
        matches!(&e.kind, EventKind::UserMessage { message_id, .. } if *message_id == input.message_id)
    });
    Ok(sent.then_some(header))
}

async fn follow_up<S: DataStorage>(ctx: &Ctx<'_, S>, task_id: &str, input: &Input) -> Result<TaskHeader, A2aError> {
    if let Some(header) = already_sent(ctx, task_id, input).await? {
        return Ok(header);
    }
    let header = existing(ctx, task_id, Gate::AwaitingInput).await?;
    let now = now_ms(ctx);
    let req = reply_request(task_id, ctx.user, &input.text, now, ctx.settings.response_format.as_deref());
    call(ctx.client, ctx.fin, ctx.settings, &req).await.map_err(|e| e.to_a2a())?;
    record_user_message(ctx, task_id, input, now).await?;
    Ok(header)
}

/// Opens a new task: one Fin call built by `build(conversation_id, now_ms)`, then the header
/// and the user message. Returns the header and whether it is new (`false`: a retry of a
/// message that already opened the task, with no Fin call).
async fn open<S: DataStorage>(
    ctx: &Ctx<'_, S>,
    input: &Input,
    mode: Mode,
    build: impl FnOnce(&str, u64) -> Result<FinRequest, A2aError>,
) -> Result<(TaskHeader, bool), A2aError> {
    let minted = mint_conversation_id(ctx.user, &input.message_id);
    if let Some(existing) = ctx.store.load_header(&minted).await {
        // A retry of a SendMessage that already started this task: no second Fin call.
        // The id hashes the caller, so another user's header cannot sit at this key.
        return if existing.user_id == ctx.user { Ok((existing, false)) } else { Err(A2aError::TaskNotFound) };
    }
    let now = now_ms(ctx);
    if !guard::allow_new_conversation(ctx.store, ctx.settings, ctx.user, now).await {
        return Err(A2aError::RateLimited { retry_after_s: Some(guard::retry_after_s(now)) });
    }
    let req = build(&minted, now)?;
    let body = call(ctx.client, ctx.fin, ctx.settings, &req).await.map_err(|e| e.to_a2a())?;
    match parse_ack(&body) {
        // The request carried the minted id, so Fin must acknowledge that id. Any other id
        // would put the task (and the caller's message) under a conversation the ownership
        // probe above never checked, and break retry idempotency: refuse, write nothing.
        Ok(ack) if ack.conversation_id != minted => {
            logger::warn!("[fin-agent-a2a-bridge] Fin acknowledged a different conversation id than requested; task not opened");
            return Err(A2aError::UpstreamProtocol);
        }
        Ok(_) => {}
        // Fin accepted the call (2xx) but the ack is not as documented. Keep tracking the
        // task under the minted id, which the request carried.
        Err(e) => logger::warn!("[fin-agent-a2a-bridge] {e}; tracking the task under the minted conversation id"),
    }
    let header = TaskHeader { task_id: minted, user_id: ctx.user.to_string(), created_at_ms: now, mode };
    let header = store_new_header(ctx.store, header, ctx.user).await?;
    record_user_message(ctx, &header.task_id, input, now).await?;
    Ok((header, true))
}

/// Writes a new task's header. When a header already exists at that id (`put_header` is
/// `Ok(false)`: a concurrent retry got there first), the stored header is reloaded and must
/// belong to `user`; another owner is `TaskNotFound`. Returns the header now stored.
async fn store_new_header<S: DataStorage>(store: &Store<'_, S>, header: TaskHeader, user: &str) -> Result<TaskHeader, A2aError> {
    let created = store.put_header(&header).await.map_err(|e| {
        logger::warn!("[fin-agent-a2a-bridge] could not store task header: {e}");
        A2aError::Internal("storage unavailable".into())
    })?;
    if created {
        return Ok(header);
    }
    match store.load_header(&header.task_id).await {
        Some(existing) if existing.user_id == user => Ok(existing),
        Some(_) => Err(A2aError::TaskNotFound),
        None => Err(A2aError::Internal("storage unavailable".into())),
    }
}

async fn start<S: DataStorage>(ctx: &Ctx<'_, S>, input: &Input) -> Result<TaskHeader, A2aError> {
    let mode = ctx.settings.mode;
    let fmt = ctx.settings.response_format.as_deref();
    let (header, _) = open(ctx, input, mode, |id, now| {
        Ok(match mode {
            Mode::Conversation => start_request(id, ctx.user, &input.text, now, fmt),
            Mode::StatelessAsk => ask_request(id, ctx.user, &input.text, now, fmt),
        })
    })
    .await?;
    Ok(header)
}

/// `run_procedure_<id>`. A builder rejection is the caller's error, mapped to `InvalidParams`
/// here and not through the generic Fin-error mapping.
async fn run_procedure<S: DataStorage>(ctx: &Ctx<'_, S>, input: &Input, procedure_id: &str) -> Result<TaskHeader, A2aError> {
    let build = |conversation_id: &str| {
        procedure_request(procedure_id, conversation_id, ctx.user, Some(&input.text))
            .map_err(|_| A2aError::InvalidParams(BAD_PROCEDURE.into()))
    };
    match &input.task_id {
        Some(task_id) => {
            if let Some(header) = already_sent(ctx, task_id, input).await? {
                return Ok(header);
            }
            let header = existing(ctx, task_id, Gate::AwaitingInput).await?;
            let req = build(task_id)?;
            let now = now_ms(ctx);
            call(ctx.client, ctx.fin, ctx.settings, &req).await.map_err(|e| e.to_a2a())?;
            record_user_message(ctx, task_id, input, now).await?;
            Ok(header)
        }
        None => Ok(open(ctx, input, ctx.settings.mode, |id, _| build(id)).await?.0),
    }
}

/// Local event that moves the task to Fin's `escalated` status at `at_ms`, so the state
/// follows `escalatedState`. The id is deterministic, so repeating it is a no-op.
async fn record_escalated<S: DataStorage>(ctx: &Ctx<'_, S>, conversation_id: &str, at_ms: u64) -> Result<(), A2aError> {
    let event = FinEvent::new(conversation_id, at_ms, EventKind::StatusUpdated { status: FinStatus::Escalated, reason: None });
    ctx.store.append_event(&event).await.map(|_| ()).map_err(|e| append_error("escalation", e))
}

/// `escalate` without a task: Fin escalates the caller's user and picks the conversation, so
/// the task is tracked under the conversation id Fin returns, which is required. A claim
/// record (see `store::escalate`) maps the retry key (the minted id) to Fin's id, so a retry
/// of the same message makes no second Fin call. Every write after the Fin call is
/// idempotent (existing header, deterministic event ids), so a retry also repairs a task
/// whose bookkeeping was cut short.
async fn escalate_by_user<S: DataStorage>(ctx: &Ctx<'_, S>, input: &Input) -> Result<TaskHeader, A2aError> {
    let storage_err = |what: &str, e: crate::store::registry::StoreError| {
        logger::warn!("[fin-agent-a2a-bridge] {what}: {e}");
        A2aError::Internal("storage unavailable".into())
    };
    let minted = mint_conversation_id(ctx.user, &input.message_id);
    let now = now_ms(ctx);
    let minted_ref = minted.as_str();
    let release = |reason: &'static str| async move {
        if let Err(e) = ctx.store.release_escalation(minted_ref, now).await {
            logger::warn!("[fin-agent-a2a-bridge] could not release escalation claim ({reason}): {e}");
        }
    };
    let (fin_id, at) = match ctx.store.claim_escalation(&minted, now).await.map_err(|e| storage_err("escalation claim", e))? {
        ClaimOutcome::Done { fin_id, at_ms } => (fin_id, at_ms),
        ClaimOutcome::InProgress => {
            return Err(A2aError::Upstream("an escalation for this message is already in progress".into()))
        }
        ClaimOutcome::Won => {
            if !guard::allow_new_conversation(ctx.store, ctx.settings, ctx.user, now).await {
                release("rate limited").await;
                return Err(A2aError::RateLimited { retry_after_s: Some(guard::retry_after_s(now)) });
            }
            let req = escalate_request(EscalateTarget::User(ctx.user), Some(input.text.as_str()));
            let body = match call(ctx.client, ctx.fin, ctx.settings, &req).await {
                Ok(b) => b,
                Err(e) => {
                    release("fin call failed").await;
                    return Err(e.to_a2a());
                }
            };
            let fin_id = match parse_conversation_id(&body) {
                Ok(id) => id,
                Err(e) => {
                    logger::warn!("[fin-agent-a2a-bridge] {e}");
                    release("invalid ack").await;
                    return Err(e.to_a2a());
                }
            };
            if let Err(e) = ctx.store.finish_escalation(&minted, &fin_id, now).await {
                // The task is still created below; a retry before the claim goes stale is
                // refused instead of escalating twice.
                logger::warn!("[fin-agent-a2a-bridge] could not record escalation alias: {e}");
            }
            (fin_id, now)
        }
    };
    let header = match ctx.store.load_header(&fin_id).await {
        Some(h) if h.user_id == ctx.user => {
            // Fin may hand back the user's conversation that is already escalated (a repeat
            // escalation, or a retry whose bookkeeping completed): a no-op, so repeated
            // escalations cannot grow the task's event list.
            if fold::is_escalated(&ctx.store.load_events(&fin_id).await) {
                return Ok(h);
            }
            h
        }
        Some(_) => return Err(A2aError::TaskNotFound),
        None => {
            let h = TaskHeader { task_id: fin_id.clone(), user_id: ctx.user.to_string(), created_at_ms: at, mode: Mode::Conversation };
            ctx.store.put_header(&h).await.map_err(|e| storage_err("could not store task header", e))?;
            h
        }
    };
    record_user_message(ctx, &fin_id, input, at).await?;
    record_escalated(ctx, &fin_id, at.saturating_add(1)).await?;
    Ok(header)
}

/// `escalate`: by conversation id when the message names an owned task, else by the caller's
/// user id (a new task, always in conversation mode: an escalation is not a one-shot ask).
/// A 2xx from Fin is taken as the escalation. Escalating a task that is already escalated is
/// an idempotent no-op that returns the task as it stands, with no second Fin call.
async fn escalate<S: DataStorage>(ctx: &Ctx<'_, S>, input: &Input) -> Result<TaskHeader, A2aError> {
    let Some(task_id) = &input.task_id else {
        return escalate_by_user(ctx, input).await;
    };
    let header = existing(ctx, task_id, Gate::NotTerminal).await?;
    if fold::is_escalated(&ctx.store.load_events(task_id).await) {
        return Ok(header);
    }
    let now = now_ms(ctx);
    let req = escalate_request(EscalateTarget::Conversation(task_id), Some(input.text.as_str()));
    call(ctx.client, ctx.fin, ctx.settings, &req).await.map_err(|e| e.to_a2a())?;
    record_user_message(ctx, task_id, input, now).await?;
    record_escalated(ctx, task_id, now.saturating_add(1)).await?;
    Ok(header)
}

/// Parses the message and runs the requested skill; shared by SendMessage and
/// SendStreamingMessage. Returns the parsed input and the task the skill acted on.
pub(super) async fn submit<S: DataStorage>(ctx: &Ctx<'_, S>, call: &Call) -> Result<(Input, TaskHeader), A2aError> {
    let input = parse_input(&call.params)?;
    let header = match (&input.skill, &input.task_id) {
        (Skill::Ask, Some(task_id)) => follow_up(ctx, task_id, &input).await?,
        (Skill::Ask, None) => start(ctx, &input).await?,
        (Skill::Procedure(id), _) => run_procedure(ctx, &input, id).await?,
        (Skill::Escalate, _) => escalate(ctx, &input).await?,
    };
    Ok((input, header))
}

/// SendMessage: returns `{"task": Task}` (the `SendMessageResponse` oneof).
pub async fn handle<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let (input, header) = submit(ctx, &call).await?;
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

    fn header(id: &str, user: &str) -> TaskHeader {
        TaskHeader { task_id: id.into(), user_id: user.into(), created_at_ms: 1, mode: Mode::Conversation }
    }

    #[test]
    fn store_new_header_checks_owner_of_an_existing_header() {
        use crate::store::testutil::{block_on, FakeStorage};
        let fake = FakeStorage::default();
        let store = Store::new(&fake, "a");
        block_on(async {
            // New: written and returned.
            assert_eq!(store_new_header(&store, header("t1", "alice"), "alice").await, Ok(header("t1", "alice")));
            // Ok(false), same owner: the stored header is returned.
            let mut retry = header("t1", "alice");
            retry.created_at_ms = 99;
            assert_eq!(store_new_header(&store, retry, "alice").await, Ok(header("t1", "alice")));
            // Ok(false), another owner: refused.
            store.put_header(&header("t2", "bob")).await.unwrap();
            assert_eq!(store_new_header(&store, header("t2", "alice"), "alice").await, Err(A2aError::TaskNotFound));
        });
    }

    #[test]
    fn minted_id_is_deterministic_and_separates_fields() {
        assert_eq!(mint_conversation_id("u", "m"), mint_conversation_id("u", "m"));
        assert_ne!(mint_conversation_id("u", "m"), mint_conversation_id("v", "m"));
        assert_ne!(mint_conversation_id("ab", "c"), mint_conversation_id("a", "bc"));
        assert_eq!(mint_conversation_id("u", "m").len(), 64);
    }
}
