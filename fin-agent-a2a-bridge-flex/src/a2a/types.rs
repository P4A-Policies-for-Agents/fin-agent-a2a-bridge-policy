// Copyright 2026 Salesforce, Inc. All rights reserved.
//! A2A v1.0 wire types (Task, Message, StreamResponse, ...). Filled in by the wire-layer task.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    #[serde(rename = "TASK_STATE_SUBMITTED")]
    Submitted,
    #[serde(rename = "TASK_STATE_WORKING")]
    Working,
    #[serde(rename = "TASK_STATE_INPUT_REQUIRED")]
    InputRequired,
    #[serde(rename = "TASK_STATE_COMPLETED")]
    Completed,
    #[serde(rename = "TASK_STATE_CANCELED")]
    Canceled,
    #[serde(rename = "TASK_STATE_FAILED")]
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    #[serde(rename = "ROLE_USER")]
    User,
    #[serde(rename = "ROLE_AGENT")]
    Agent,
}

/// v1.0 Part: no `kind` discriminator; exactly one of text/raw/url/data is set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Base64-encoded bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

impl Part {
    pub fn text(s: impl Into<String>) -> Self {
        Part { text: Some(s.into()), ..Part::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub role: Role,
    #[serde(default)]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// RFC 3339 timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub artifact_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub context_id: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    pub task_id: String,
    pub context_id: String,
    pub status: TaskStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    pub task_id: String,
    pub context_id: String,
    pub artifact: Artifact,
    #[serde(default)]
    pub append: bool,
    #[serde(default)]
    pub last_chunk: bool,
}

/// Streaming / send response wrapper: exactly one member is present on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamResponse {
    Task(Task),
    Message(Message),
    StatusUpdate(TaskStatusUpdateEvent),
    ArtifactUpdate(TaskArtifactUpdateEvent),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_state_wire_names() {
        assert_eq!(serde_json::to_value(TaskState::Working).unwrap(), json!("TASK_STATE_WORKING"));
        assert_eq!(serde_json::to_value(TaskState::InputRequired).unwrap(), json!("TASK_STATE_INPUT_REQUIRED"));
        assert_eq!(serde_json::to_value(TaskState::Completed).unwrap(), json!("TASK_STATE_COMPLETED"));
        assert_eq!(serde_json::to_value(TaskState::Failed).unwrap(), json!("TASK_STATE_FAILED"));
        assert_eq!(serde_json::to_value(TaskState::Canceled).unwrap(), json!("TASK_STATE_CANCELED"));
        assert_eq!(serde_json::to_value(TaskState::Submitted).unwrap(), json!("TASK_STATE_SUBMITTED"));
    }

    #[test]
    fn role_wire_names() {
        assert_eq!(serde_json::to_value(Role::User).unwrap(), json!("ROLE_USER"));
        assert_eq!(serde_json::to_value(Role::Agent).unwrap(), json!("ROLE_AGENT"));
    }

    #[test]
    fn task_serializes_camel_case_and_skips_empty() {
        let t = Task {
            id: "t1".into(),
            context_id: "c1".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: vec![],
            history: vec![],
            metadata: None,
        };
        assert_eq!(
            serde_json::to_value(&t).unwrap(),
            json!({"id":"t1","contextId":"c1","status":{"state":"TASK_STATE_WORKING"}})
        );
    }

    #[test]
    fn message_roundtrip() {
        let v = json!({"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}],"taskId":"t1"});
        let m: Message = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(m.role, Role::User);
        assert_eq!(m.parts[0].text.as_deref(), Some("hi"));
        assert_eq!(serde_json::to_value(&m).unwrap(), v);
    }

    #[test]
    fn stream_response_is_externally_tagged() {
        let sr = StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: "t".into(),
            context_id: "c".into(),
            status: TaskStatus { state: TaskState::Completed, message: None, timestamp: None },
        });
        assert_eq!(
            serde_json::to_value(&sr).unwrap(),
            json!({"statusUpdate":{"taskId":"t","contextId":"c","status":{"state":"TASK_STATE_COMPLETED"}}})
        );
        let m = StreamResponse::Message(Message {
            message_id: "m".into(), context_id: None, task_id: None, role: Role::Agent,
            parts: vec![Part::text("x")], metadata: None,
        });
        assert_eq!(serde_json::to_value(&m).unwrap()["message"]["role"], "ROLE_AGENT");
    }

    #[test]
    fn artifact_update_fields() {
        let sr = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: "t".into(), context_id: "c".into(),
            artifact: Artifact { artifact_id: "a".into(), name: None, description: None, parts: vec![Part::text("y")], metadata: None },
            append: true, last_chunk: false,
        });
        let v = serde_json::to_value(&sr).unwrap();
        assert_eq!(v["artifactUpdate"]["artifact"]["artifactId"], "a");
        assert_eq!(v["artifactUpdate"]["lastChunk"], false);
        assert_eq!(v["artifactUpdate"]["append"], true);
    }
}
