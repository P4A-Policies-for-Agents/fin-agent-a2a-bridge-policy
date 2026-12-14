// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Integration tests: the built WASM in Flex local mode (Docker), Fin, the push receiver and
//! the API backend mocked by httpmock. See `tests/README.md` and `common/mod.rs`.
//!
//! Every test registers the backend sentinel first and asserts it saw zero requests: each
//! A2A call is answered by the policy, never proxied to the API's upstream.

mod common;

use std::time::Duration;

use common::*;
use pdk_test::pdk_test;
use serde_json::json;

/// HARD GATE. A new-task blocking SendMessage runs the production composition on the store
/// the built policy uses (`DataStorageBuilder::remote`): Fin is called once, a signed webhook
/// delivered while the request waits settles the task, and the response carries the settled
/// state. The API backend receives zero requests across the whole flow.
#[pdk_test]
async fn hard_gate_blocking_send_settled_by_webhook_during_wait() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let id = minted_task_id("alice", "gate-1");
    let start = h.fin_ack("/fin/start", &id).await;

    let send = h.rpc(Some("alice"), Some("1.0"), "SendMessage", send_params("gate-1", None, false));
    // Concurrently: wait until the policy has called Fin, then deliver the signed webhook.
    let deliver = async {
        let called = eventually(Duration::from_secs(10), || async { start.hits_async().await >= 1 }).await;
        assert!(called, "the blocking SendMessage never called Fin");
        h.webhook(&replied(&id, "Your order ships today.", "complete"), None).await
    };
    let (sent, delivered) = tokio::join!(send, deliver);
    assert_eq!(delivered?, 200, "webhook refused");
    let (status, b) = sent?;

    assert_eq!(status, 200, "{b}");
    let task = &b["result"]["task"];
    assert_eq!(task["id"], id.as_str(), "{b}");
    assert_eq!(state_of(task), "TASK_STATE_COMPLETED", "the blocking response must carry the settled state: {b}");
    assert_eq!(task["artifacts"][0]["parts"][0]["text"], "Your order ships today.", "{b}");
    start.assert_hits_async(1).await;
    backend.assert_hits_async(0).await;
    Ok(())
}

/// SendMessage (returnImmediately) → signed webhook → GetTask, on JSON-RPC.
#[pdk_test]
async fn jsonrpc_send_webhook_get_task_round_trip() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let id = minted_task_id("alice", "rt-1");
    let start = h.fin_ack("/fin/start", &id).await;

    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "SendMessage", send_params("rt-1", None, true)).await?;
    assert_eq!(status, 200, "{b}");
    let task = &b["result"]["task"];
    assert_eq!(task["id"], id.as_str(), "{b}");
    assert_eq!(state_of(task), "TASK_STATE_WORKING", "{b}");
    start.assert_hits_async(1).await;

    assert_eq!(h.webhook(&replied(&id, "It ships tomorrow.", "complete"), None).await?, 200);

    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "GetTask", json!({"id": id})).await?;
    assert_eq!(status, 200);
    assert_eq!(state_of(&b["result"]), "TASK_STATE_COMPLETED", "{b}");
    assert_eq!(b["result"]["artifacts"][0]["parts"][0]["text"], "It ships tomorrow.", "{b}");
    backend.assert_hits_async(0).await;
    Ok(())
}

/// The same round trip on HTTP+JSON: `POST /message:send`, webhook, `GET /tasks/{id}`.
#[pdk_test]
async fn http_json_send_webhook_get_task_round_trip() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let id = minted_task_id("alice", "rest-1");
    let start = h.fin_ack("/fin/start", &id).await;

    let (status, b) = h.rest("POST", "/message:send", Some("alice"), Some(send_params("rest-1", None, true))).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["task"]["id"], id.as_str(), "{b}");
    assert_eq!(state_of(&b["task"]), "TASK_STATE_WORKING", "{b}");
    start.assert_hits_async(1).await;

    assert_eq!(h.webhook(&replied(&id, "Refund issued.", "complete"), None).await?, 200);

    let (status, b) = h.rest("GET", &format!("/tasks/{id}"), Some("alice"), None).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(state_of(&b), "TASK_STATE_COMPLETED", "{b}");
    assert_eq!(b["artifacts"][0]["parts"][0]["text"], "Refund issued.", "{b}");
    backend.assert_hits_async(0).await;
    Ok(())
}

/// An unsupported `A2A-Version` is VersionNotSupported on both bindings: JSON-RPC in-band
/// (HTTP 200, -32009) and HTTP+JSON 400 FAILED_PRECONDITION. Neither calls Fin. With the
/// header opt-in, a supported call resolves the caller and reaches the handler (TaskNotFound).
#[pdk_test]
async fn version_gate_rejects_unsupported_version_on_both_bindings() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let fin = h.fin_ack("/fin/start", "unused").await;

    let (status, b) = h.rpc(Some("alice"), Some("0.3"), "SendMessage", send_params("v-1", None, true)).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["error"]["code"], -32009, "{b}");
    assert_eq!(b["error"]["data"][0]["reason"], "VERSION_NOT_SUPPORTED", "{b}");

    let (status, ct, text) =
        h.rest_raw("POST", "/message:send", Some("alice"), Some("0.3"), Some(send_params("v-2", None, true))).await?;
    assert_eq!(status, 400, "{text}");
    assert!(ct.starts_with("application/json"), "{ct}");
    let b: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(b["error"]["code"], 400, "{b}");
    assert_eq!(b["error"]["status"], "FAILED_PRECONDITION", "{b}");
    assert_eq!(b["error"]["details"][0]["reason"], "VERSION_NOT_SUPPORTED", "{b}");

    // Supported version: the gate passes and the handler answers.
    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "GetTask", json!({"id": "missing"})).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["error"]["code"], -32001, "{b}");
    let (status, _) = h.rest("GET", "/tasks/missing", Some("alice"), None).await?;
    assert_eq!(status, 404);

    fin.assert_hits_async(0).await;
    backend.assert_hits_async(0).await;
    Ok(())
}

/// SendStreamingMessage (buffered) answers `text/event-stream` with the task, artifact and
/// status events once a webhook settles the task during the stream window.
#[pdk_test]
async fn streaming_send_returns_buffered_event_stream() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let id = minted_task_id("alice", "sse-1");
    let start = h.fin_ack("/fin/start", &id).await;

    let stream = h.rest_raw("POST", "/message:stream", Some("alice"), Some("1.0"), Some(send_params("sse-1", None, false)));
    let deliver = async {
        let called = eventually(Duration::from_secs(10), || async { start.hits_async().await >= 1 }).await;
        assert!(called, "the stream never called Fin");
        h.webhook(&replied(&id, "Streamed answer.", "complete"), None).await
    };
    let (streamed, delivered) = tokio::join!(stream, deliver);
    assert_eq!(delivered?, 200);
    let (status, ct, text) = streamed?;

    assert_eq!(status, 200, "{text}");
    assert!(ct.starts_with("text/event-stream"), "{ct}");
    let frames = sse_frames(&text);
    assert_eq!(kinds(&frames), ["task", "artifactUpdate", "statusUpdate"], "{text}");
    assert_eq!(frames[0]["task"]["id"], id.as_str(), "{text}");
    assert_eq!(frames[1]["artifactUpdate"]["artifact"]["parts"][0]["text"], "Streamed answer.", "{text}");
    assert_eq!(frames[2]["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED", "{text}");
    start.assert_hits_async(1).await;
    backend.assert_hits_async(0).await;
    Ok(())
}

/// A push config on an allow-listed host receives a push after a webhook event; a host that
/// is not on `pushAllowedHosts` is refused when the config is created.
#[pdk_test]
async fn push_delivered_to_allow_listed_host_and_other_hosts_refused() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({"pushAllowedHosts": [FIN_HOST]}))).await?;
    let backend = h.backend_sentinel().await;
    let id = minted_task_id("alice", "push-1");
    let start = h.fin_ack("/fin/start", &id).await;
    let receiver_path = format!("{RECEIVER_PREFIX}it");
    let receiver = h
        .mock
        .mock_async(|when, then| {
            when.method(httpmock::Method::POST)
                .path(receiver_path.as_str())
                .header("x-a2a-notification-token", "it-push-token")
                .body_contains("statusUpdate")
                .body_contains("TASK_STATE_COMPLETED");
            then.status(200);
        })
        .await;

    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "SendMessage", send_params("push-1", None, true)).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(state_of(&b["result"]["task"]), "TASK_STATE_WORKING", "{b}");
    start.assert_hits_async(1).await;

    // Not on the allow-list: refused at config time, nothing stored.
    let refused = json!({"taskId": id, "id": "evil", "url": "https://hooks.example.com/x"});
    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "CreateTaskPushNotificationConfig", refused).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["error"]["code"], -32602, "{b}");
    assert_eq!(b["error"]["data"][0]["metadata"]["detail"], "push notification url host is not allowed", "{b}");

    let url = format!("https://{FIN_HOST}{RECEIVER_PREFIX}it");
    let config = json!({"taskId": id, "id": "p1", "url": url, "token": "it-push-token"});
    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "CreateTaskPushNotificationConfig", config).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["result"]["id"], "p1", "{b}");
    assert!(b["result"].get("token").is_none(), "the token is write-only: {b}");

    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "ListTaskPushNotificationConfigs", json!({"taskId": id})).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["result"]["configs"].as_array().map(Vec::len), Some(1), "only the allowed config is stored: {b}");

    assert_eq!(h.webhook(&replied(&id, "Pushed answer.", "complete"), None).await?, 200);
    let pushed = eventually(Duration::from_secs(10), || async { receiver.hits_async().await >= 1 }).await;
    assert!(pushed, "the allow-listed receiver never got a push");
    backend.assert_hits_async(0).await;
    Ok(())
}

/// A webhook with a wrong signature is rejected (401) and changes no task state.
#[pdk_test]
async fn bad_hmac_webhook_rejected_without_state_change() -> anyhow::Result<()> {
    let h = Harness::start(header_identity_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let id = minted_task_id("alice", "hmac-1");
    let start = h.fin_ack("/fin/start", &id).await;

    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "SendMessage", send_params("hmac-1", None, true)).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(state_of(&b["result"]["task"]), "TASK_STATE_WORKING", "{b}");
    start.assert_hits_async(1).await;

    let forged = replied(&id, "Forged answer.", "complete");
    assert_eq!(h.webhook(&forged, Some("not-the-webhook-secret")).await?, 401);

    let (status, b) = h.rpc(Some("alice"), Some("1.0"), "GetTask", json!({"id": id})).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(state_of(&b["result"]), "TASK_STATE_WORKING", "a forged webhook changed the task: {b}");
    assert!(!b.to_string().contains("Forged answer."), "{b}");
    backend.assert_hits_async(0).await;
    Ok(())
}

/// Default config (no `userIdExpr`): no authenticated principal, so a spoofed `x-user-id`
/// is not an identity and the call is refused before Fin is called. The header opt-in is
/// exercised by every other test here (`header_identity_config`).
#[pdk_test]
async fn default_identity_rejects_spoofed_user_header() -> anyhow::Result<()> {
    let h = Harness::start(policy_config(json!({}))).await?;
    let backend = h.backend_sentinel().await;
    let fin = h.fin_ack("/fin/start", &minted_task_id("mallory", "id-1")).await;

    let (status, b) = h.rpc(Some("mallory"), Some("1.0"), "SendMessage", send_params("id-1", None, true)).await?;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["error"]["code"], -32602, "{b}");
    assert_eq!(b["error"]["data"][0]["metadata"]["detail"], "caller identity is missing", "{b}");

    let (status, ct, text) =
        h.rest_raw("POST", "/message:send", Some("mallory"), Some("1.0"), Some(send_params("id-2", None, true))).await?;
    assert_eq!(status, 400, "{ct} {text}");
    let status_body: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(status_body["error"]["code"], 400, "{text}");
    assert_eq!(status_body["error"]["status"], "INVALID_ARGUMENT", "{text}");
    assert_eq!(status_body["error"]["details"][0]["reason"], "INVALID_PARAMS", "{text}");
    assert_eq!(status_body["error"]["details"][0]["metadata"]["detail"], "caller identity is missing", "{text}");

    fin.assert_hits_async(0).await;
    backend.assert_hits_async(0).await;
    Ok(())
}
