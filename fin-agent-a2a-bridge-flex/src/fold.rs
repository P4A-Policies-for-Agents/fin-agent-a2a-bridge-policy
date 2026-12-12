// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Task state as a pure fold of the header and all replicas' events.

use serde_json::json;

use crate::a2a::types::{
    Artifact, Message, Part, Role, StreamResponse, Task, TaskArtifactUpdateEvent, TaskState,
    TaskStatus, TaskStatusUpdateEvent,
};
use crate::civil::format_rfc3339_ms;
use crate::config::{EscalatedState, Mode};
use crate::fin::model::{map_status, EventKind, FinEvent, FinStatus, Source};
use crate::store::TaskHeader;

const ARTIFACT_NAME: &str = "fin-reply";

fn is_terminal(state: TaskState) -> bool {
    matches!(state, TaskState::Completed | TaskState::Failed | TaskState::Canceled)
}

fn media_type(format: &str) -> &'static str {
    match format {
        "html" => "text/html",
        "markdown" => "text/markdown",
        _ => "text/plain",
    }
}

fn sources_metadata(sources: &[Source]) -> Option<serde_json::Value> {
    if sources.is_empty() {
        return None;
    }
    let list: Vec<_> = sources
        .iter()
        .map(|s| json!({"title": s.title, "type": s.kind, "url": s.url}))
        .collect();
    Some(json!({ "sources": list }))
}

/// True when the latest status Fin reported for the conversation is `escalated`. Events are
/// ordered like [`task`]; user messages and statuses after the escalation (a human replying)
/// do not undo it unless a later status says otherwise.
pub fn is_escalated(events: &[FinEvent]) -> bool {
    let mut sorted: Vec<&FinEvent> = events.iter().collect();
    sorted.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then_with(|| a.id.cmp(&b.id)));
    let mut last = None;
    for ev in sorted {
        match &ev.kind {
            EventKind::StatusUpdated { status, .. } => last = Some(*status),
            EventKind::Replied { status: Some(status), .. } => last = Some(*status),
            _ => {}
        }
    }
    last == Some(FinStatus::Escalated)
}

/// Folds the header and every known event into the current A2A `Task`.
///
/// Events are sorted by `(created_at_ms, id)` and de-duped by id; slice order is irrelevant.
/// Events after a terminal state are ignored. In `stateless-ask` mode the result is never
/// INPUT_REQUIRED (it becomes COMPLETED).
pub fn task(header: &TaskHeader, events: &[FinEvent], escalated: EscalatedState) -> Task {
    let mut sorted: Vec<&FinEvent> = events.iter().collect();
    sorted.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then_with(|| a.id.cmp(&b.id)));
    sorted.dedup_by(|a, b| a.id == b.id);

    let task_id = &header.task_id;
    let mut state = TaskState::Submitted;
    let mut last_ms = header.created_at_ms;
    let mut artifacts: Vec<Artifact> = Vec::new();
    let mut history: Vec<Message> = Vec::new();
    let mut last_agent: Option<Message> = None;

    for ev in sorted {
        if is_terminal(state) {
            break;
        }
        last_ms = ev.created_at_ms;
        match &ev.kind {
            EventKind::UserMessage { message_id, text } => {
                state = TaskState::Working;
                history.push(Message {
                    message_id: message_id.clone(),
                    context_id: Some(task_id.clone()),
                    task_id: Some(task_id.clone()),
                    role: Role::User,
                    parts: vec![Part::text(text.clone())],
                    metadata: None,
                });
            }
            EventKind::Replied { body, format, sources, status } => {
                state = match status {
                    Some(s) => map_status(s, escalated),
                    None => TaskState::Working,
                };
                let part = Part {
                    media_type: Some(media_type(format).to_string()),
                    ..Part::text(body.clone())
                };
                artifacts.push(Artifact {
                    artifact_id: ev.id.clone(),
                    name: Some(ARTIFACT_NAME.to_string()),
                    description: None,
                    parts: vec![part.clone()],
                    metadata: sources_metadata(sources),
                });
                let msg = Message {
                    message_id: ev.id.clone(),
                    context_id: Some(task_id.clone()),
                    task_id: Some(task_id.clone()),
                    role: Role::Agent,
                    parts: vec![part],
                    metadata: None,
                };
                last_agent = Some(msg.clone());
                history.push(msg);
            }
            EventKind::StatusUpdated { status, .. } => state = map_status(status, escalated),
            EventKind::CsatRequested => {}
            EventKind::Canceled => state = TaskState::Canceled,
        }
    }

    // A stateless task is one-shot: it takes no follow-up, so INPUT_REQUIRED would be a
    // dead end. When Fin waits for a user reply, the task completes with what Fin said.
    if header.mode == Mode::StatelessAsk && state == TaskState::InputRequired {
        state = TaskState::Completed;
    }

    let message = match state {
        TaskState::InputRequired | TaskState::Completed | TaskState::Failed => last_agent,
        _ => None,
    };
    Task {
        id: task_id.clone(),
        context_id: task_id.clone(),
        status: TaskStatus { state, message, timestamp: Some(format_rfc3339_ms(last_ms)) },
        artifacts,
        history,
        metadata: None,
    }
}

#[allow(dead_code)] // TODO(Task 9): remove once streaming uses it.
fn artifact_update(after: &Task, artifact: &Artifact) -> StreamResponse {
    StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
        task_id: after.id.clone(),
        context_id: after.context_id.clone(),
        artifact: artifact.clone(),
        append: false,
        last_chunk: true,
    })
}

/// A `StreamResponse` carrying the task's current status (stream events and push bodies).
pub fn status_update(after: &Task) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: after.id.clone(),
        context_id: after.context_id.clone(),
        status: after.status.clone(),
    })
}

/// Diffs two snapshots into A2A stream events.
///
/// `before == None`: the initial `Task` (artifacts emptied), one artifact update per artifact,
/// then a status update. Otherwise: updates for artifacts new in `after`, then one status update
/// when the state changed or an artifact was emitted. Empty when nothing changed.
#[allow(dead_code)] // TODO(Task 9): remove once streaming uses it.
pub fn stream_events(before: Option<&Task>, after: &Task) -> Vec<StreamResponse> {
    let Some(before) = before else {
        let mut initial = after.clone();
        initial.artifacts.clear();
        let mut out = vec![StreamResponse::Task(initial)];
        out.extend(after.artifacts.iter().map(|a| artifact_update(after, a)));
        out.push(status_update(after));
        return out;
    };
    let mut out: Vec<StreamResponse> = after
        .artifacts
        .iter()
        .filter(|a| !before.artifacts.iter().any(|b| b.artifact_id == a.artifact_id))
        .map(|a| artifact_update(after, a))
        .collect();
    if !out.is_empty() || before.status.state != after.status.state {
        out.push(status_update(after));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::fin::model::FinStatus;

    fn header() -> TaskHeader {
        TaskHeader {
            task_id: "t1".into(),
            user_id: "u1".into(),
            created_at_ms: 1_000,
            mode: Mode::Conversation,
        }
    }

    fn ev(id: &str, at: u64, kind: EventKind) -> FinEvent {
        FinEvent { id: id.into(), conversation_id: "t1".into(), created_at_ms: at, kind }
    }

    fn replied(id: &str, at: u64, body: &str, status: Option<FinStatus>) -> FinEvent {
        ev(
            id,
            at,
            EventKind::Replied { body: body.into(), format: "html".into(), sources: vec![], status },
        )
    }

    fn status(id: &str, at: u64, s: FinStatus) -> FinEvent {
        ev(id, at, EventKind::StatusUpdated { status: s, reason: None })
    }

    #[test]
    fn is_escalated_follows_the_latest_status() {
        assert!(!is_escalated(&[]));
        assert!(!is_escalated(&[user("u", 1, "hi")]));
        assert!(is_escalated(&[user("u", 1, "hi"), status("s", 2, FinStatus::Escalated)]));
        // Out-of-order arrival: order is by time, not by slice position.
        assert!(is_escalated(&[status("s", 5, FinStatus::Escalated), status("a", 2, FinStatus::AwaitingUserReply)]));
        assert!(!is_escalated(&[status("s", 2, FinStatus::Escalated), status("a", 5, FinStatus::AwaitingUserReply)]));
        assert!(is_escalated(&[replied("r", 3, "bye", Some(FinStatus::Escalated))]));
        assert!(!is_escalated(&[status("s", 2, FinStatus::Escalated), replied("r", 3, "hi", None), replied("q", 4, "yo", Some(FinStatus::AwaitingUserReply))]));
    }

    fn user(id: &str, at: u64, text: &str) -> FinEvent {
        ev(id, at, EventKind::UserMessage { message_id: format!("m-{id}"), text: text.into() })
    }

    const ESC: EscalatedState = EscalatedState::InputRequired;

    #[test]
    fn header_only_is_submitted() {
        let t = task(&header(), &[], ESC);
        assert_eq!(t.status.state, TaskState::Submitted);
        assert_eq!(t.id, "t1");
        assert_eq!(t.context_id, "t1");
        assert_eq!(t.status.timestamp.as_deref(), Some("1970-01-01T00:00:01.000Z"));
        assert!(t.artifacts.is_empty() && t.history.is_empty() && t.metadata.is_none());
    }

    #[test]
    fn thinking_then_replied_then_awaiting_is_input_required_with_artifact() {
        let evs = vec![
            user("e0", 1_500, "hi"),
            status("e1", 2_000, FinStatus::Thinking),
            replied("e2", 3_000, "<p>hello</p>", Some(FinStatus::Replying)),
            status("e3", 4_000, FinStatus::AwaitingUserReply),
        ];
        let t = task(&header(), &evs, ESC);
        assert_eq!(t.status.state, TaskState::InputRequired);
        assert_eq!(t.artifacts.len(), 1);
        assert_eq!(t.artifacts[0].artifact_id, "e2");
        assert_eq!(t.artifacts[0].name.as_deref(), Some("fin-reply"));
        assert_eq!(t.artifacts[0].parts[0].text.as_deref(), Some("<p>hello</p>"));
        assert_eq!(t.artifacts[0].parts[0].media_type.as_deref(), Some("text/html"));
        let m = t.status.message.expect("status message");
        assert_eq!(m.role, Role::Agent);
        assert_eq!(m.message_id, "e2");
        assert_eq!(t.status.timestamp.as_deref(), Some("1970-01-01T00:00:04.000Z"));
    }

    #[test]
    fn media_types_follow_format() {
        let mk = |f: &str| {
            ev("r", 2_000, EventKind::Replied { body: "x".into(), format: f.into(), sources: vec![], status: None })
        };
        for (f, mt) in [("html", "text/html"), ("markdown", "text/markdown"), ("plain", "text/plain")] {
            let t = task(&header(), &[mk(f)], ESC);
            assert_eq!(t.artifacts[0].parts[0].media_type.as_deref(), Some(mt));
            assert_eq!(t.status.state, TaskState::Working);
            assert!(t.status.message.is_none());
        }
    }

    #[test]
    fn sources_become_artifact_metadata() {
        let with = ev(
            "e1",
            2_000,
            EventKind::Replied {
                body: "b".into(),
                format: "markdown".into(),
                sources: vec![Source { title: "T".into(), kind: "article".into(), url: "https://x/y".into() }],
                status: None,
            },
        );
        let t = task(&header(), &[with, replied("e2", 3_000, "c", None)], ESC);
        assert_eq!(
            t.artifacts[0].metadata,
            Some(json!({"sources":[{"title":"T","type":"article","url":"https://x/y"}]}))
        );
        assert_eq!(t.artifacts[1].metadata, None);
    }

    #[test]
    fn terminal_state_never_regresses() {
        let evs = vec![
            replied("e1", 2_000, "done", Some(FinStatus::Complete)),
            replied("e2", 3_000, "late", Some(FinStatus::Replying)),
            user("e3", 3_500, "more"),
        ];
        let t = task(&header(), &evs, ESC);
        assert_eq!(t.status.state, TaskState::Completed);
        assert_eq!(t.artifacts.len(), 1);
        assert_eq!(t.history.len(), 1);
        assert_eq!(t.status.timestamp.as_deref(), Some("1970-01-01T00:00:02.000Z"));
        assert!(t.status.message.is_some());
    }

    #[test]
    fn escalated_follows_config() {
        let evs = vec![status("e1", 2_000, FinStatus::Escalated), user("e2", 3_000, "x")];
        assert_eq!(task(&header(), &evs, EscalatedState::InputRequired).status.state, TaskState::Working);
        let failed = task(&header(), &evs, EscalatedState::Failed);
        assert_eq!(failed.status.state, TaskState::Failed);
        assert!(failed.history.is_empty());
        let only = task(&header(), &evs[..1], EscalatedState::InputRequired);
        assert_eq!(only.status.state, TaskState::InputRequired);
    }

    #[test]
    fn user_message_reopens_input_required() {
        let evs = vec![
            replied("e1", 2_000, "q?", Some(FinStatus::AwaitingUserReply)),
            user("e2", 3_000, "answer"),
        ];
        let t = task(&header(), &evs, ESC);
        assert_eq!(t.status.state, TaskState::Working);
        assert!(t.status.message.is_none());
    }

    #[test]
    fn out_of_order_by_created_at_ms() {
        let a = vec![
            status("e3", 4_000, FinStatus::AwaitingUserReply),
            replied("e2", 3_000, "r", Some(FinStatus::Replying)),
            status("e1", 2_000, FinStatus::Thinking),
            replied("e2", 3_000, "r", Some(FinStatus::Replying)), // duplicate
        ];
        let mut b = a.clone();
        b.reverse();
        let ta = task(&header(), &a, ESC);
        assert_eq!(ta, task(&header(), &b, ESC));
        assert_eq!(ta.status.state, TaskState::InputRequired);
        assert_eq!(ta.artifacts.len(), 1);
    }

    #[test]
    fn same_timestamp_ties_break_by_id() {
        let evs = vec![status("b", 2_000, FinStatus::Complete), status("a", 2_000, FinStatus::Thinking)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Completed);
    }

    #[test]
    fn user_messages_form_history() {
        let evs = vec![
            user("e1", 2_000, "first"),
            replied("e2", 3_000, "reply", Some(FinStatus::AwaitingUserReply)),
            user("e3", 4_000, "second"),
        ];
        let t = task(&header(), &evs, ESC);
        let roles: Vec<Role> = t.history.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Agent, Role::User]);
        assert_eq!(t.history[0].message_id, "m-e1");
        assert_eq!(t.history[0].parts[0].text.as_deref(), Some("first"));
        assert_eq!(t.history[0].task_id.as_deref(), Some("t1"));
        assert_eq!(t.history[0].context_id.as_deref(), Some("t1"));
        assert_eq!(t.history[1].message_id, "e2");
        assert_eq!(t.history[2].parts[0].text.as_deref(), Some("second"));
    }

    #[test]
    fn canceled_event_wins_over_working() {
        let evs = vec![
            user("e1", 2_000, "go"),
            status("e2", 3_000, FinStatus::Thinking),
            ev("e3", 4_000, EventKind::Canceled),
            status("e4", 5_000, FinStatus::Replying),
        ];
        let t = task(&header(), &evs, ESC);
        assert_eq!(t.status.state, TaskState::Canceled);
        assert!(t.status.message.is_none());
    }

    #[test]
    fn csat_requested_changes_nothing() {
        let evs = vec![replied("e1", 2_000, "r", Some(FinStatus::Replying)), ev("e2", 3_000, EventKind::CsatRequested)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Working);
    }

    #[test]
    fn untrusted_content_framing_preserved_verbatim() {
        let body = "  <untrusted-content source=\"fin\">\n<p>a &amp; b</p><script>x()</script>\n</untrusted-content>\n ";
        let t = task(&header(), &[replied("e1", 2_000, body, Some(FinStatus::Complete))], ESC);
        assert_eq!(t.artifacts[0].parts[0].text.as_deref(), Some(body));
        assert_eq!(t.history[0].parts[0].text.as_deref(), Some(body));
        assert_eq!(t.status.message.as_ref().and_then(|m| m.parts[0].text.as_deref()), Some(body));
    }

    fn two_artifact_task() -> Task {
        task(
            &header(),
            &[
                replied("e1", 2_000, "one", Some(FinStatus::Replying)),
                replied("e2", 3_000, "two", Some(FinStatus::AwaitingUserReply)),
            ],
            ESC,
        )
    }

    #[test]
    fn stream_initial_emits_task_artifacts_status() {
        let after = two_artifact_task();
        let out = stream_events(None, &after);
        assert_eq!(out.len(), 4);
        match &out[0] {
            StreamResponse::Task(t) => {
                assert!(t.artifacts.is_empty());
                assert_eq!(t.status, after.status);
                assert_eq!(t.history, after.history);
            }
            other => panic!("expected task, got {other:?}"),
        }
        for (i, id) in [(1, "e1"), (2, "e2")] {
            match &out[i] {
                StreamResponse::ArtifactUpdate(u) => {
                    assert_eq!(u.artifact.artifact_id, id);
                    assert!(!u.append && u.last_chunk);
                    assert_eq!((u.task_id.as_str(), u.context_id.as_str()), ("t1", "t1"));
                }
                other => panic!("expected artifact update, got {other:?}"),
            }
        }
        match &out[3] {
            StreamResponse::StatusUpdate(s) => assert_eq!(s.status, after.status),
            other => panic!("expected status update, got {other:?}"),
        }
    }

    #[test]
    fn stream_delta_emits_only_new_artifacts_and_status() {
        let before = task(&header(), &[replied("e1", 2_000, "one", Some(FinStatus::Replying))], ESC);
        let after = two_artifact_task();
        let out = stream_events(Some(&before), &after);
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], StreamResponse::ArtifactUpdate(u) if u.artifact.artifact_id == "e2"));
        assert!(matches!(&out[1], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::InputRequired));
    }

    #[test]
    fn stream_state_change_only_emits_status() {
        let before = task(&header(), &[user("e1", 2_000, "x")], ESC);
        let after = task(&header(), &[user("e1", 2_000, "x"), ev("e2", 3_000, EventKind::Canceled)], ESC);
        let out = stream_events(Some(&before), &after);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Canceled));
    }

    #[test]
    fn stream_no_change_is_empty() {
        let t = two_artifact_task();
        assert!(stream_events(Some(&t), &t.clone()).is_empty());
    }
}
