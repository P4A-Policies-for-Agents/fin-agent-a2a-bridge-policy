// Copyright 2026 Salesforce, Inc. All rights reserved.
//! GetTask, ListTasks and CancelTask. All are scoped to the caller: another user's task is
//! indistinguishable from an unknown one.

use pdk::data_storage::DataStorage;
use pdk::logger;
use serde_json::{json, Value};

use super::{bool_param, load_owned, now_ms, ok, trim_history, uint_param, Reply};
use crate::a2a::error::A2aError;
use crate::a2a::route::Call;
use crate::a2a::types::{Task, TaskState};
use crate::fin::model::{EventKind, FinEvent};
use crate::store::TaskHeader;
use crate::{fold, Ctx};

const DEFAULT_PAGE_SIZE: u64 = 50;
const MAX_PAGE_SIZE: u64 = 100;

pub(super) fn task_id(call: &Call) -> Result<&str, A2aError> {
    call.task_id
        .as_deref()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| A2aError::InvalidParams("id is required".into()))
}

async fn current<S: DataStorage>(ctx: &Ctx<'_, S>, header: &TaskHeader) -> Task {
    let events = ctx.store.load_events(&header.task_id).await;
    fold::task(header, &events, ctx.settings.escalated_state)
}

/// Serialises a task for a response; a failure is an internal error with no detail.
fn task_value(task: &Task) -> Result<Value, A2aError> {
    serde_json::to_value(task).map_err(|_| {
        logger::warn!("[fin-agent-a2a-bridge] could not serialise task");
        A2aError::Internal("internal error".into())
    })
}

/// GetTask: the caller's task, history trimmed to `historyLength` when given.
pub async fn get<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let id = task_id(&call)?;
    let history_length = uint_param(&call.params, "historyLength")?;
    let header = load_owned(ctx, id).await?;
    let mut task = current(ctx, &header).await;
    trim_history(&mut task, history_length);
    Ok(ok(&call, task_value(&task)?))
}

fn state_name(state: TaskState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// ListTasks: the caller's tasks, most recently updated first, optionally filtered by
/// `contextId` and `status`, paginated by an offset `pageToken`. Artifacts are omitted
/// unless `includeArtifacts` is true.
pub async fn list<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let p = &call.params;
    let str_param = |k: &str| p.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let context_id = str_param("contextId");
    let status = str_param("status");
    let page_size = uint_param(p, "pageSize")?.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
        return Err(A2aError::InvalidParams(format!("pageSize must be between 1 and {MAX_PAGE_SIZE}")));
    }
    let offset = match str_param("pageToken") {
        None => 0,
        Some(t) => t
            .parse::<usize>()
            .map_err(|_| A2aError::InvalidParams("pageToken is invalid".into()))?,
    };
    let history_length = uint_param(p, "historyLength")?;
    let include_artifacts = bool_param(p, "includeArtifacts")?.unwrap_or(false);

    let mut tasks: Vec<Task> = Vec::new();
    for id in ctx.store.list_task_ids_by_user(ctx.user).await {
        if context_id.is_some_and(|c| c != id) {
            continue;
        }
        // An index entry without a readable header is skipped (see `put_header`).
        let Some(header) = ctx.store.load_header(&id).await.filter(|h| h.user_id == ctx.user) else {
            continue;
        };
        let task = current(ctx, &header).await;
        if status.is_some_and(|s| s != state_name(task.status.state)) {
            continue;
        }
        tasks.push(task);
    }
    // RFC 3339 timestamps of one fixed format sort lexicographically.
    tasks.sort_by(|a, b| b.status.timestamp.cmp(&a.status.timestamp).then_with(|| a.id.cmp(&b.id)));

    let total = tasks.len();
    let page_len = usize::try_from(page_size).unwrap_or(usize::MAX);
    let end = offset.saturating_add(page_len).min(total);
    let next_page_token = if end < total { end.to_string() } else { String::new() };
    let page: Vec<Task> = tasks
        .into_iter()
        .skip(offset)
        .take(page_len)
        .map(|mut t| {
            trim_history(&mut t, history_length);
            if !include_artifacts {
                t.artifacts.clear();
            }
            t
        })
        .collect();
    Ok(ok(
        &call,
        json!({
            "tasks": page,
            "nextPageToken": next_page_token,
            "pageSize": page_size,
            "totalSize": total,
        }),
    ))
}

/// CancelTask: records a local `Canceled` event. Fin has no cancel API, so this marks the
/// A2A task canceled for every replica's fold; the Fin conversation itself is not stopped
/// and later Fin events for it are ignored. Idempotent: canceling a canceled task returns it
/// unchanged. COMPLETED and FAILED tasks are not cancelable.
pub async fn cancel<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    let id = task_id(&call)?;
    let header = load_owned(ctx, id).await?;
    let task = current(ctx, &header).await;
    let task = match task.status.state {
        TaskState::Canceled => task,
        TaskState::Completed | TaskState::Failed => return Err(A2aError::TaskNotCancelable),
        TaskState::Submitted | TaskState::Working | TaskState::InputRequired => {
            let event = FinEvent::new(id, now_ms(ctx), EventKind::Canceled);
            ctx.store.append_event(&event).await.map_err(|e| {
                logger::warn!("[fin-agent-a2a-bridge] could not record cancellation: {e}");
                A2aError::Internal("storage unavailable".into())
            })?;
            current(ctx, &header).await
        }
    };
    Ok(ok(&call, task_value(&task)?))
}
