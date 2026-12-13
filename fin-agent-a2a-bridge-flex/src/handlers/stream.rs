// Copyright 2026 Salesforce, Inc. All rights reserved.
//! SendStreamingMessage and SubscribeToTask, buffered.
//!
//! Both operations wait for the task to settle, at most `min(STREAM_WINDOW_MS, maxBlockMs)`,
//! then answer with one `text/event-stream` body holding the events collected so far. Relay
//! streaming is not offered (spike S5, `docs/agent-notes/2026-12-13-s5-streaming.md`).
//! Every error is raised before the body is built, so errors are plain error responses.

use pdk::data_storage::DataStorage;

use super::send::{is_settled, submit, wait_settled};
use super::{load_owned, Reply};
use crate::a2a::error::A2aError;
use crate::a2a::route::Call;
use crate::a2a::types::TaskState;
use crate::{fold, sse, Ctx};

/// Longest a streaming call waits for events.
pub const STREAM_WINDOW_MS: u64 = 10_000;

fn window_ms<S: DataStorage>(ctx: &Ctx<'_, S>) -> u64 {
    STREAM_WINDOW_MS.min(ctx.settings.max_block_ms)
}

/// SendStreamingMessage: the same submit as SendMessage, then the Task, its artifacts and
/// its status as SSE events.
pub async fn send<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let (input, header) = submit(ctx, &call).await?;
    let budget = if input.return_immediately { 0 } else { window_ms(ctx) };
    let task = wait_settled(ctx, &header, budget).await;
    Ok(Reply::Sse(sse::body(&call, &fold::stream_events(None, &task))?))
}

/// SubscribeToTask: the task's snapshot, then what changed until it settles or the window
/// ends. A task that is already terminal cannot be subscribed to.
pub async fn subscribe<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let id = call
        .task_id
        .as_deref()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| A2aError::InvalidParams("id is required".into()))?;
    let header = load_owned(ctx, id).await?;
    let events = ctx.store.load_events(id).await;
    let start = fold::task(&header, &events, ctx.settings.escalated_state);
    if matches!(start.status.state, TaskState::Completed | TaskState::Failed | TaskState::Canceled) {
        return Err(A2aError::UnsupportedOperation("task is in a terminal state".into()));
    }
    let mut out = fold::stream_events(None, &start);
    if !is_settled(start.status.state) {
        let end = wait_settled(ctx, &header, window_ms(ctx)).await;
        out.extend(fold::stream_events(Some(&start), &end));
    }
    Ok(Reply::Sse(sse::body(&call, &out)?))
}
