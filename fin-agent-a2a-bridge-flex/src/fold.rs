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

/// Fin closing its side of the conversation. After an escalation this does not finish the
/// task: the conversation is with a human, so the task keeps the escalated state.
fn is_close(status: FinStatus) -> bool {
    matches!(status, FinStatus::Resolved | FinStatus::Complete)
}

/// True while the task is held escalated: an `escalated` status (a Replied event can carry
/// it) is in the log and no user message has arrived since. Derived from the same pass as
/// [`task`], so the two cannot drift. A repeat `escalate` is a no-op while this is true. It folds with `input-required` as the
/// escalated state and is only reachable for non-terminal conversation tasks (the `escalate`
/// gate rejects terminal ones first), where that choice cannot change the answer.
pub fn is_escalated(events: &[FinEvent]) -> bool {
    fold_events("", 0, events, EscalatedState::InputRequired).1
}

/// Folds the header and every known event into the current A2A `Task`.
///
/// Events are sorted by `(created_at_ms, id)` and de-duped by id; slice order is irrelevant.
/// Events after a terminal state are ignored. While the task is held escalated, a Fin
/// `resolved` or `complete` keeps the escalated state; only a user message lifts the hold
/// (the task reopens to WORKING), or the task is canceled. Other Fin statuses (`thinking`,
/// `replying`, ...) show their normal state but do not lift the hold. In `stateless-ask`
/// mode a conversation never reports INPUT_REQUIRED (it becomes COMPLETED).
pub fn task(header: &TaskHeader, events: &[FinEvent], escalated: EscalatedState) -> Task {
    let (mut t, _) = fold_events(&header.task_id, header.created_at_ms, events, escalated);
    // A stateless task is one-shot: it takes no follow-up, so INPUT_REQUIRED would be a
    // dead end. When Fin waits for a user reply, the task completes with what Fin said.
    if header.mode == Mode::StatelessAsk && t.status.state == TaskState::InputRequired {
        t.status.state = TaskState::Completed;
    }
    t
}

/// The single pass behind [`task`] and [`is_escalated`]: the folded task (before the stateless
/// override) and whether the task is held escalated.
fn fold_events(task_id: &str, created_at_ms: u64, events: &[FinEvent], escalated: EscalatedState) -> (Task, bool) {
    let mut sorted: Vec<&FinEvent> = events.iter().collect();
    // At the same millisecond: other events, then closes, then user messages. An escalation
    // and Fin's close in one tick read escalate-then-close whatever the ids hash to, and a
    // user message in the same tick as a close reopens the held task (the close cannot
    // complete it first).
    let rank = |e: &FinEvent| match &e.kind {
        EventKind::StatusUpdated { status, .. } | EventKind::Replied { status: Some(status), .. } => is_close(*status) as u8,
        EventKind::UserMessage { .. } => 2,
        _ => 0,
    };
    sorted.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then_with(|| rank(a).cmp(&rank(b))).then_with(|| a.id.cmp(&b.id)));
    sorted.dedup_by(|a, b| a.id == b.id);

    let task_id = &task_id.to_string();
    let mut state = TaskState::Submitted;
    let mut last_ms = created_at_ms;
    let mut artifacts: Vec<Artifact> = Vec::new();
    let mut history: Vec<Message> = Vec::new();
    let mut last_agent: Option<Message> = None;
    // True from an `escalated` status until a user message arrives.
    let mut held = false;
    let apply = |status: &FinStatus, held: &mut bool| {
        if *status == FinStatus::Escalated {
            *held = true;
        }
        map_status(if *held && is_close(*status) { &FinStatus::Escalated } else { status }, escalated)
    };

    for ev in sorted {
        if is_terminal(state) {
            break;
        }
        last_ms = ev.created_at_ms;
        match &ev.kind {
            EventKind::UserMessage { message_id, text } => {
                state = TaskState::Working;
                held = false;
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
                    Some(s) => apply(s, &mut held),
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
            EventKind::StatusUpdated { status, .. } => state = apply(status, &mut held),
            EventKind::CsatRequested => {}
            EventKind::Canceled => state = TaskState::Canceled,
        }
    }

    let message = match state {
        TaskState::InputRequired | TaskState::Completed | TaskState::Failed => last_agent,
        _ => None,
    };
    let t = Task {
        id: task_id.clone(),
        context_id: task_id.clone(),
        status: TaskStatus { state, message, timestamp: Some(format_rfc3339_ms(last_ms)) },
        artifacts,
        history,
        metadata: None,
    };
    (t, held)
}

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
    fn is_escalated_is_the_hold() {
        assert!(!is_escalated(&[]));
        assert!(!is_escalated(&[user("u", 1, "hi")]));
        assert!(is_escalated(&[user("u", 1, "hi"), status("s", 2, FinStatus::Escalated)]));
        // Out-of-order arrival: order is by time, not by slice position.
        assert!(is_escalated(&[status("s", 5, FinStatus::Escalated), status("a", 2, FinStatus::AwaitingUserReply)]));
        assert!(is_escalated(&[replied("r", 3, "bye", Some(FinStatus::Escalated))]));
        // Only a user message lifts the hold; other Fin statuses and closes do not.
        for later in [FinStatus::AwaitingUserReply, FinStatus::Thinking, FinStatus::Replying, FinStatus::Resolved, FinStatus::Complete] {
            assert!(is_escalated(&[status("s", 2, FinStatus::Escalated), status("c", 3, later)]), "{later:?}");
            assert!(is_escalated(&[status("s", 2, FinStatus::Escalated), replied("c", 3, "x", Some(later))]), "{later:?}");
        }
        assert!(is_escalated(&[status("s", 2, FinStatus::Escalated), replied("r", 3, "hi", None)]));
        assert!(!is_escalated(&[status("s", 2, FinStatus::Escalated), user("u", 3, "more")]));
        assert!(!is_escalated(&[status("c", 3, FinStatus::Resolved)]));
        // A new escalation after a reopen holds again.
        assert!(is_escalated(&[status("s", 2, FinStatus::Escalated), user("u", 3, "more"), status("t", 4, FinStatus::Escalated)]));
    }

    #[test]
    fn is_escalated_agrees_with_the_folded_state() {
        use FinStatus::*;
        let seqs: Vec<Vec<FinEvent>> = vec![
            vec![status("a", 2, Escalated), status("b", 3, Resolved)],
            vec![status("a", 2, Escalated), user("b", 3, "x"), status("c", 4, Resolved)],
            vec![status("a", 2, Escalated), user("b", 3, "x")],
            vec![status("a", 2, Escalated), replied("b", 3, "x", Some(Replying)), status("c", 4, Complete)],
            vec![status("a", 2, Escalated), status("b", 3, Thinking)],
            vec![status("a", 2, Escalated), status("b", 3, AwaitingUserReply)],
            vec![status("a", 2, Escalated), user("b", 3, "x"), status("c", 4, Escalated), status("d", 5, Resolved)],
            vec![status("a", 2, Resolved)],
        ];
        for evs in seqs {
            let state = task(&header(), &evs, ESC).status.state;
            // Held means the task shows an escalated-or-in-between state, never Completed by a close.
            if is_escalated(&evs) {
                assert_ne!(state, TaskState::Completed, "{evs:?}");
                assert_ne!(state, TaskState::Canceled, "{evs:?}");
            }
            // Conversely, a Completed task is never held.
            if state == TaskState::Completed {
                assert!(!is_escalated(&evs), "{evs:?}");
            }
        }
        // Held shows INPUT_REQUIRED after a close; unheld (user message first) completes.
        let held = vec![status("a", 2, Escalated), status("b", 3, Resolved)];
        assert!(is_escalated(&held));
        assert_eq!(task(&header(), &held, ESC).status.state, TaskState::InputRequired);
        let lifted = vec![status("a", 2, Escalated), user("b", 3, "x"), status("c", 4, Resolved)];
        assert!(!is_escalated(&lifted));
        assert_eq!(task(&header(), &lifted, ESC).status.state, TaskState::Completed);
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
        // Two non-close events: the lower id applies first, so the higher id's state wins.
        let evs = vec![status("b", 2_000, FinStatus::Thinking), status("a", 2_000, FinStatus::AwaitingUserReply)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Working);
        let evs = vec![status("a", 2_000, FinStatus::Thinking), status("b", 2_000, FinStatus::AwaitingUserReply)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::InputRequired);
    }

    #[test]
    fn same_ms_close_sorts_after_non_close_but_before_a_user_message() {
        // Any id order: escalated, close, user at one ms reopens (WORKING), hold lifted.
        for (e, c, u) in [("a", "b", "c"), ("c", "b", "a"), ("b", "c", "a")] {
            let evs = vec![
                status(c, 2_000, FinStatus::Resolved),
                user(u, 2_000, "more"),
                status(e, 2_000, FinStatus::Escalated),
            ];
            let t = task(&header(), &evs, ESC);
            assert_eq!(t.status.state, TaskState::Working, "{e}{c}{u}");
            assert!(!is_escalated(&evs));
        }
        // A close with a non-close event at the same ms: the non-close applies first.
        let evs = vec![status("a", 2_000, FinStatus::Complete), status("b", 2_000, FinStatus::Thinking)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Completed);
    }

    #[test]
    fn escalate_then_resolved_or_complete_stays_input_required() {
        for closing in [FinStatus::Resolved, FinStatus::Complete] {
            let evs = vec![
                user("e1", 1_500, "help"),
                status("e2", 2_000, FinStatus::Escalated),
                status("e3", 3_000, closing),
            ];
            let t = task(&header(), &evs, ESC);
            assert_eq!(t.status.state, TaskState::InputRequired, "{closing:?}");
            let r = replied("e4", 4_000, "closing words", Some(closing));
            let mut with_reply = evs.clone();
            with_reply.push(r);
            assert_eq!(task(&header(), &with_reply, ESC).status.state, TaskState::InputRequired, "replied {closing:?}");
        }
        // The escalation can also arrive on a reply.
        let evs = vec![replied("e1", 2_000, "a human will help", Some(FinStatus::Escalated)), status("e2", 3_000, FinStatus::Resolved)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::InputRequired);
    }

    #[test]
    fn escalate_failed_then_resolved_stays_failed() {
        let evs = vec![status("e1", 2_000, FinStatus::Escalated), status("e2", 3_000, FinStatus::Resolved)];
        assert_eq!(task(&header(), &evs, EscalatedState::Failed).status.state, TaskState::Failed);
    }

    #[test]
    fn resolved_without_escalation_is_completed() {
        let evs = vec![user("e1", 1_500, "hi"), status("e2", 2_000, FinStatus::Resolved)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Completed);
    }

    #[test]
    fn escalate_then_cancel_is_canceled() {
        let evs = vec![
            status("e1", 2_000, FinStatus::Escalated),
            status("e2", 3_000, FinStatus::Resolved),
            ev("e3", 4_000, EventKind::Canceled),
        ];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Canceled);
        let evs = vec![status("e1", 2_000, FinStatus::Escalated), ev("e3", 4_000, EventKind::Canceled)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Canceled);
    }

    #[test]
    fn user_message_after_escalation_lifts_the_hold() {
        // The existing reopen rule applies (user message -> Working); a Resolved after it is a
        // new close by Fin and completes the task.
        let evs = vec![
            status("e1", 2_000, FinStatus::Escalated),
            user("e2", 3_000, "one more thing"),
            status("e3", 4_000, FinStatus::Resolved),
        ];
        assert_eq!(task(&header(), &evs[..2], ESC).status.state, TaskState::Working);
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Completed);
    }

    #[test]
    fn other_statuses_after_escalation_show_their_state_but_keep_the_hold() {
        let evs = vec![status("e1", 2_000, FinStatus::Escalated), status("e2", 3_000, FinStatus::Thinking)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Working);
        for closing in [FinStatus::Resolved, FinStatus::Complete] {
            let mut with_close = evs.clone();
            with_close.push(status("e3", 4_000, closing));
            assert_eq!(task(&header(), &with_close, ESC).status.state, TaskState::InputRequired, "thinking {closing:?}");
            // API 2.16+ shape: Fin's closing words are replied(replying), then a separate close.
            let shape_216 = vec![
                status("e1", 2_000, FinStatus::Escalated),
                replied("e2", 3_000, "closing words", Some(FinStatus::Replying)),
                status("e3", 4_000, closing),
            ];
            let mid = task(&header(), &shape_216[..2], ESC);
            assert_eq!(mid.status.state, TaskState::Working);
            assert_eq!(task(&header(), &shape_216, ESC).status.state, TaskState::InputRequired, "replying {closing:?}");
            // A reply without a status field behaves the same for the hold.
            let none = vec![
                status("e1", 2_000, FinStatus::Escalated),
                replied("e2", 3_000, "closing words", None),
                status("e3", 4_000, closing),
            ];
            assert_eq!(task(&header(), &none, ESC).status.state, TaskState::InputRequired, "none {closing:?}");
        }
        // awaiting_user_reply after escalation is INPUT_REQUIRED either way.
        let evs = vec![
            status("e1", 2_000, FinStatus::Escalated),
            status("e2", 3_000, FinStatus::AwaitingUserReply),
            status("e3", 4_000, FinStatus::Resolved),
        ];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::InputRequired);
    }

    #[test]
    fn hold_is_independent_of_arrival_order() {
        // Same-ms tie, either id order, either slice order: the close reads after the escalation.
        for (eid, cid) in [("a", "b"), ("b", "a")] {
            let evs = vec![
                ev(eid, 2_000, EventKind::StatusUpdated { status: FinStatus::Escalated, reason: None }),
                ev(cid, 2_000, EventKind::StatusUpdated { status: FinStatus::Resolved, reason: None }),
            ];
            let mut rev = evs.clone();
            rev.reverse();
            assert_eq!(task(&header(), &evs, ESC), task(&header(), &rev, ESC));
            assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::InputRequired, "{eid}/{cid}");
            assert!(is_escalated(&rev));
        }
        // Reversed slice, distinct timestamps.
        let evs = vec![status("b", 2_000, FinStatus::Escalated), status("c", 3_000, FinStatus::Resolved)];
        let mut rev = evs.clone();
        rev.reverse();
        assert_eq!(task(&header(), &rev, ESC).status.state, TaskState::InputRequired);
    }

    #[test]
    fn close_stamped_before_the_escalation_completes_first() {
        // Clock skew: Fin's close carries an earlier stamp than the local escalation. Order is
        // all the fold has, so this reads as a close before any escalation: COMPLETED
        // (terminal; the later escalation is ignored). Known limit, see the report.
        let evs = vec![status("c", 2_000, FinStatus::Resolved), status("e", 2_500, FinStatus::Escalated)];
        assert_eq!(task(&header(), &evs, ESC).status.state, TaskState::Completed);
    }

    #[test]
    fn stateless_escalated_then_resolved_is_completed() {
        let mut h = header();
        h.mode = Mode::StatelessAsk;
        let evs = vec![status("e1", 2_000, FinStatus::Escalated), status("e2", 3_000, FinStatus::Resolved)];
        assert_eq!(task(&h, &evs, ESC).status.state, TaskState::Completed);
        assert_eq!(task(&h, &evs, EscalatedState::Failed).status.state, TaskState::Failed);
    }

    #[test]
    fn stream_after_escalation_emits_no_completion_for_a_later_resolved() {
        let escalated = vec![user("e0", 1_500, "help"), status("e1", 2_000, FinStatus::Escalated)];
        let mut closed = escalated.clone();
        closed.push(status("e2", 3_000, FinStatus::Resolved));
        let before = task(&header(), &escalated, ESC);
        let after = task(&header(), &closed, ESC);
        assert_eq!(before.status.state, TaskState::InputRequired);
        let out = stream_events(Some(&before), &after);
        assert!(
            !out.iter().any(|e| matches!(e, StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Completed)),
            "{out:?}"
        );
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
