// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Fin Agent API models, status mapping and normalized events.

use crate::a2a::types::TaskState;
use crate::config::EscalatedState;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Conversation status as reported by Fin (API responses and webhooks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinStatus {
    Thinking,
    Replying,
    AwaitingUserReply,
    Escalated,
    Resolved,
    Complete,
}

impl FinStatus {
    pub fn parse(s: &str) -> Option<FinStatus> {
        match s {
            "thinking" => Some(FinStatus::Thinking),
            "replying" => Some(FinStatus::Replying),
            "awaiting_user_reply" => Some(FinStatus::AwaitingUserReply),
            "escalated" => Some(FinStatus::Escalated),
            "resolved" => Some(FinStatus::Resolved),
            "complete" => Some(FinStatus::Complete),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            FinStatus::Thinking => "thinking",
            FinStatus::Replying => "replying",
            FinStatus::AwaitingUserReply => "awaiting_user_reply",
            FinStatus::Escalated => "escalated",
            FinStatus::Resolved => "resolved",
            FinStatus::Complete => "complete",
        }
    }
}

/// Binding status map: Fin status to A2A task state.
pub fn map_status(status: &FinStatus, escalated: EscalatedState) -> TaskState {
    match status {
        FinStatus::Thinking | FinStatus::Replying => TaskState::Working,
        FinStatus::AwaitingUserReply => TaskState::InputRequired,
        FinStatus::Escalated => match escalated {
            EscalatedState::InputRequired => TaskState::InputRequired,
            EscalatedState::Failed => TaskState::Failed,
        },
        FinStatus::Resolved | FinStatus::Complete => TaskState::Completed,
    }
}

/// A source Fin cited in a reply (`type` is `article` or `external`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub title: String,
    pub kind: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    Replied {
        body: String,
        format: String,
        sources: Vec<Source>,
        /// `replying` on API 2.16+, `awaiting_user_reply`/`complete` on older versions.
        status: Option<FinStatus>,
    },
    StatusUpdated {
        status: FinStatus,
        reason: Option<String>,
    },
    CsatRequested,
    /// Local event: the user's message that started a turn.
    UserMessage { message_id: String, text: String },
    /// Local event: the task was canceled through A2A.
    Canceled,
}

impl EventKind {
    /// Stable type tag used in the event id hash.
    pub fn type_name(&self) -> &'static str {
        match self {
            EventKind::Replied { .. } => "replied",
            EventKind::StatusUpdated { .. } => "status_updated",
            EventKind::CsatRequested => "csat_requested",
            EventKind::UserMessage { .. } => "user_message",
            EventKind::Canceled => "canceled",
        }
    }

    /// The part of the payload that distinguishes two events of the same type and time.
    fn hash_body(&self) -> String {
        match self {
            EventKind::Replied { body, .. } => body.clone(),
            EventKind::StatusUpdated { status, reason } => {
                format!("{}\u{0}{}", status.as_str(), reason.as_deref().unwrap_or(""))
            }
            EventKind::CsatRequested | EventKind::Canceled => String::new(),
            EventKind::UserMessage { message_id, .. } => message_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinEvent {
    pub id: String,
    pub conversation_id: String,
    pub created_at_ms: u64,
    pub kind: EventKind,
}

impl FinEvent {
    pub fn new(conversation_id: &str, created_at_ms: u64, kind: EventKind) -> FinEvent {
        let id = event_id(conversation_id, created_at_ms, kind.type_name(), &kind.hash_body());
        FinEvent { id, conversation_id: conversation_id.to_string(), created_at_ms, kind }
    }
}

/// Deterministic event id: hex SHA-256 over the length-prefixed fields, so a redelivered
/// webhook maps to the same id and field boundaries cannot collide.
pub fn event_id(conversation_id: &str, created_at_ms: u64, event_type: &str, body: &str) -> String {
    let mut h = Sha256::new();
    for part in [conversation_id, &created_at_ms.to_string(), event_type, body] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    to_hex(&h.finalize())
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a::types::TaskState;
    use crate::config::EscalatedState;

    #[test]
    fn status_map_table_all_statuses_both_escalated_states() {
        use FinStatus::*;
        use TaskState as T;
        let cases = [
            (Thinking, EscalatedState::InputRequired, T::Working),
            (Thinking, EscalatedState::Failed, T::Working),
            (Replying, EscalatedState::InputRequired, T::Working),
            (Replying, EscalatedState::Failed, T::Working),
            (AwaitingUserReply, EscalatedState::InputRequired, T::InputRequired),
            (AwaitingUserReply, EscalatedState::Failed, T::InputRequired),
            (Escalated, EscalatedState::InputRequired, T::InputRequired),
            (Escalated, EscalatedState::Failed, T::Failed),
            (Resolved, EscalatedState::InputRequired, T::Completed),
            (Resolved, EscalatedState::Failed, T::Completed),
            (Complete, EscalatedState::InputRequired, T::Completed),
            (Complete, EscalatedState::Failed, T::Completed),
        ];
        for (status, esc, want) in cases {
            assert_eq!(map_status(&status, esc), want, "{status:?} / {esc:?}");
        }
    }

    #[test]
    fn status_parses_wire_names() {
        assert_eq!(FinStatus::parse("awaiting_user_reply"), Some(FinStatus::AwaitingUserReply));
        assert_eq!(FinStatus::parse("thinking"), Some(FinStatus::Thinking));
        assert_eq!(FinStatus::parse("bogus"), None);
        assert_eq!(FinStatus::Escalated.as_str(), "escalated");
    }

    #[test]
    fn event_id_is_deterministic_and_input_sensitive() {
        let a = event_id("c1", 10, "replied", "hi");
        assert_eq!(a, event_id("c1", 10, "replied", "hi"));
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, event_id("c2", 10, "replied", "hi"));
        assert_ne!(a, event_id("c1", 11, "replied", "hi"));
        assert_ne!(a, event_id("c1", 10, "status_updated", "hi"));
        assert_ne!(a, event_id("c1", 10, "replied", "ho"));
        // field boundaries are unambiguous
        assert_ne!(event_id("c1", 10, "replied", "x"), event_id("c1", 1, "0replied", "x"));
    }

    #[test]
    fn local_events_get_ids() {
        let e = FinEvent::new("c1", 5, EventKind::Canceled);
        assert_eq!(e.conversation_id, "c1");
        assert_eq!(e.id, event_id("c1", 5, "canceled", ""));
    }
}
