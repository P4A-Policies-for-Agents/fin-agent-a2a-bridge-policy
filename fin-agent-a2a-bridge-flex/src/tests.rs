// Copyright 2026 Salesforce, Inc. All rights reserved.
//! pdk-unit tests of the request pipeline. Fin is a mocked upstream; nothing leaves the
//! process.

/// Test-only route that appends a `FinEvent` to the store, standing in for the webhook
/// ingestion that Task 8 adds. Compiled only under `cfg(test)`.
pub mod hook {
    use pdk::data_storage::DataStorage;
    use pdk::hl::{Flow, Response};

    use crate::fin::model::FinEvent;
    use crate::store::Store;

    pub const EVENTS_PATH: &str = "/__test/events";

    pub async fn handle<S: DataStorage>(method: &str, path: &str, body: &[u8], store: &Store<'_, S>) -> Option<Flow<()>> {
        if path != EVENTS_PATH || method != "POST" {
            return None;
        }
        let status = match serde_json::from_slice::<FinEvent>(body) {
            Ok(ev) => match store.append_event(&ev).await {
                Ok(_) => 204,
                Err(_) => 500,
            },
            Err(_) => 400,
        };
        Some(Flow::Break(Response::new(status)))
    }
}

mod pipeline {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::task::Poll;
    use std::time::Duration;

    use pdk_unit::{UnitHttpMessage, UnitHttpRequest, UnitHttpResponse, UnitLogLevel, UnitTest, UnitTestBuilder, UnitTestRequest};
    use serde_json::{json, Value};

    use super::hook::EVENTS_PATH;
    use crate::fin::model::{EventKind, FinEvent, FinStatus};

    const FIN_HOST: &str = "api.intercom.io";
    const TOKEN: &str = "tok-secret-123";
    /// The conversation id Fin assigns to a user-only escalation in these tests.
    /// Fin's conversation id for alice's user-only escalation (see `echo_ack`).
    const FIN_ESCALATION_ID: &str = "fin-esc-conv-alice";

    /// Every Fin call the mock saw: (path, JSON body).
    type Calls = Rc<RefCell<Vec<(String, Value)>>>;
    type Responder = Rc<dyn Fn(&str, &Value) -> UnitHttpResponse>;

    fn config(extra: Value) -> String {
        let mut c = json!({
            "accessToken": TOKEN,
            "webhookSecret": "whsec-123",
            "maxBlockMs": 2000,
            "pollIntervalMs": 500,
            // Most pipeline tests identify the caller by header; the default (principal) is
            // exercised by the `principal_*` tests, which override this.
            "userIdExpr": "attributes.headers['x-user-id']",
        });
        if let (Some(base), Some(more)) = (c.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        c.to_string()
    }

    /// Acknowledges like Fin: echoes the request's conversation_id.
    fn echo_ack(_path: &str, body: &Value) -> UnitHttpResponse {
        // A user-only escalate carries no conversation_id: Fin answers with ITS OWN id (one per
        // user), which is deliberately different from any id the policy mints.
        let id = body.get("conversation_id").cloned().unwrap_or_else(|| {
            json!(format!("fin-esc-conv-{}", body["user"]["id"].as_str().unwrap_or("unknown")))
        });
        let ack = json!({"conversation_id": id, "status": "thinking"});
        UnitHttpResponse::new(200).with_header("content-type", "application/json").with_body(ack.to_string())
    }

    fn header<'a>(req: &'a UnitHttpRequest, name: &str) -> Option<&'a str> {
        req.header(name).or_else(|| req.header(&name.to_ascii_lowercase()))
    }

    fn tester_with(extra: Value, respond: Responder) -> (UnitTest, Calls) {
        let (builder, calls) = builder_with(extra, respond);
        (builder.with_entrypoint(crate::configure), calls)
    }

    fn builder_with(extra: Value, respond: Responder) -> (UnitTestBuilder, Calls) {
        let calls: Calls = Rc::new(RefCell::new(Vec::new()));
        let seen = calls.clone();
        let builder = UnitTestBuilder::default()
            .set_log_level(UnitLogLevel::Disabled)
            .with_config(config(extra))
            .with_http_upstream_from_authority(FIN_HOST, move |req: UnitHttpRequest| {
                // The wire contract Fin expects on every call.
                assert_eq!(header(&req, "Authorization"), Some(format!("Bearer {TOKEN}").as_str()));
                assert_eq!(header(&req, "Intercom-Version"), Some("2.18"));
                let path = req.header(":path").unwrap_or_default().to_string();
                let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
                // Fin takes exactly one of conversation_id or user on escalate; every other call carries user.id.
                let by_conversation = path == "/fin/escalate" && body.get("conversation_id").is_some();
                if !body.is_null() && !by_conversation {
                    assert!(body["user"]["id"].is_string(), "user.id missing in {body}");
                }
                seen.borrow_mut().push((path.clone(), body.clone()));
                respond(&path, &body)
            });
        (builder, calls)
    }

    fn tester(extra: Value) -> (UnitTest, Calls) {
        tester_with(extra, Rc::new(echo_ack))
    }

    fn rpc_as(user: Option<&str>, method: &str, params: Value) -> UnitHttpRequest {
        let mut req = UnitHttpRequest::post()
            .with_path("/")
            .with_header("a2a-version", "1.0")
            .with_header("content-type", "application/json")
            .with_body(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string());
        if let Some(u) = user {
            req = req.with_header("x-user-id", u);
        }
        req
    }

    fn rpc(method: &str, params: Value) -> UnitHttpRequest {
        rpc_as(Some("alice"), method, params)
    }

    fn send_params(message_id: &str, task_id: Option<&str>, return_immediately: bool) -> Value {
        let mut message = json!({"messageId": message_id, "role": "ROLE_USER", "parts": [{"text": "Where is my order?"}]});
        if let Some(t) = task_id {
            message["taskId"] = json!(t);
        }
        json!({"message": message, "configuration": {"returnImmediately": return_immediately}})
    }

    fn body(r: &UnitHttpResponse) -> Value {
        serde_json::from_slice(r.body()).unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(r.body())))
    }

    fn rpc_error_code(r: &UnitHttpResponse) -> i64 {
        assert_eq!(r.status_code(), 200, "JSON-RPC errors are in-band");
        body(r)["error"]["code"].as_i64().unwrap_or_else(|| panic!("no error in {}", body(r)))
    }

    fn state_of(task: &Value) -> &str {
        task["status"]["state"].as_str().unwrap_or_default()
    }

    /// Starts a task for `alice` without waiting; returns its id.
    fn start_task(t: &mut UnitTest, message_id: &str) -> String {
        start_task_as(t, "alice", message_id)
    }

    fn start_task_as(t: &mut UnitTest, user: &str, message_id: &str) -> String {
        let r = t.request(rpc_as(Some(user), "SendMessage", send_params(message_id, None, true)));
        let b = body(&r);
        b["result"]["task"]["id"].as_str().unwrap_or_else(|| panic!("no task in {b}")).to_string()
    }

    fn inject(t: &mut UnitTest, task_id: &str, at_ms: u64, kind: EventKind) {
        let ev = FinEvent::new(task_id, at_ms, kind);
        let r = t.request(UnitHttpRequest::post().with_path(EVENTS_PATH).with_body(serde_json::to_string(&ev).unwrap()));
        assert_eq!(r.status_code(), 204);
    }

    fn status_event(s: FinStatus) -> EventKind {
        EventKind::StatusUpdated { status: s, reason: None }
    }

    /// Drives a request to completion; returns the response and the ticks it needed.
    fn drive(t: &mut UnitTest, req: UnitHttpRequest) -> (UnitHttpResponse, u32) {
        let mut pending = t.request_partial(req);
        let mut ticks = 0;
        loop {
            if let Poll::Ready(r) = pending.poll() {
                return (r, ticks);
            }
            assert!(ticks < 1_000, "request never completed");
            t.tick();
            ticks += 1;
        }
    }

    // pdk-unit 1.11 cannot resume a request-body filter that awaits a timer right after an
    // outbound call in the same phase: once the call is answered, the harness treats the
    // still-pending filter as a mid-stream re-park and forwards the request upstream. The
    // real gateway just waits. So these two tests open the task with `returnImmediately`
    // (the Fin call), then run the wait loop on a retry of the same SendMessage, which
    // reuses the task without calling Fin and goes through the same `settle` loop. The
    // test build also uses local storage for the same reason (see `open_storage`).
    fn open_then_retry(t: &mut UnitTest) -> (String, UnitTestRequest) {
        let id = start_task(t, "m1");
        (id, t.request_partial(rpc("SendMessage", send_params("m1", None, false))))
    }

    /// Covers the retry path only: a second SendMessage with the same messageId reuses the
    /// task without a Fin call and runs the `settle` wait loop, checking that the wait ends at `maxBlockMs` with the task still WORKING.
    /// Runs on local storage (test-build `open_storage`). It does NOT cover the production
    /// composition (new task: Fin call, then wait, on remote storage).
    // Production composition (remote store, Fin call, wait settled by a webhook, zero backend
    // requests): tests/requests.rs `hard_gate_blocking_send_settled_by_webhook_during_wait`.
    #[test]
    fn send_message_returns_working_when_budget_exhausted() {
        let (mut t, calls) = tester(json!({"maxBlockMs": 1000}));
        let (id, mut pending) = open_then_retry(&mut t);
        let mut ticks = 0;
        let r = loop {
            if let Poll::Ready(r) = pending.poll() {
                break r;
            }
            assert!(ticks < 1_000, "request never completed");
            t.tick();
            ticks += 1;
        };
        let b = body(&r);
        let task = &b["result"]["task"];
        assert_eq!(state_of(task), "TASK_STATE_WORKING");
        assert_eq!(task["id"], id.as_str());
        assert_eq!(task["id"], task["contextId"]);
        assert_eq!(b["id"], 1);
        assert!(ticks >= 2, "should have waited the 1000 ms budget, ticked {ticks}");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "/fin/start");
        assert_eq!(calls[0].1["conversation_id"], id.as_str());
        assert_eq!(calls[0].1["user"]["id"], "alice");
        assert_eq!(calls[0].1["message"]["body"], "Where is my order?");
    }

    /// Covers the retry path only: a second SendMessage with the same messageId reuses the
    /// task without a Fin call and runs the `settle` wait loop, checking that the wait ends as soon as a webhook event completes the task.
    /// Runs on local storage (test-build `open_storage`). It does NOT cover the production
    /// composition (new task: Fin call, then wait, on remote storage).
    // Production composition (remote store, Fin call, wait settled by a webhook, zero backend
    // requests): tests/requests.rs `hard_gate_blocking_send_settled_by_webhook_during_wait`.
    #[test]
    fn send_message_blocks_until_webhook_event_then_completed() {
        let (mut t, _calls) = tester(json!({"maxBlockMs": 60000}));
        let (task_id, mut pending) = open_then_retry(&mut t);
        for _ in 0..3 {
            assert!(pending.poll().is_pending(), "must block while Fin has not answered");
            t.tick();
        }
        let reply = EventKind::Replied {
            body: "It ships tomorrow.".into(),
            format: "markdown".into(),
            sources: vec![],
            status: Some(FinStatus::Complete),
        };
        inject(&mut t, &task_id, 4_000_000_000_000, reply);
        let mut ticks = 0;
        let r = loop {
            if let Poll::Ready(r) = pending.poll() {
                break r;
            }
            assert!(ticks < 10, "must complete soon after the webhook event");
            t.tick();
            ticks += 1;
        };
        let b = body(&r);
        let task = &b["result"]["task"];
        assert_eq!(state_of(task), "TASK_STATE_COMPLETED");
        assert_eq!(task["id"], task_id.as_str());
        assert_eq!(task["artifacts"][0]["parts"][0]["text"], "It ships tomorrow.");
    }

    #[test]
    fn return_immediately_skips_wait() {
        let (mut t, calls) = tester(json!({"maxBlockMs": 60000}));
        let (r, ticks) = drive(&mut t, rpc("SendMessage", send_params("m1", None, true)));
        assert!(ticks <= 1, "returnImmediately must not wait, ticked {ticks}");
        assert_eq!(state_of(&body(&r)["result"]["task"]), "TASK_STATE_WORKING");
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn retried_send_message_reuses_the_task() {
        let (mut t, calls) = tester(json!({}));
        let a = start_task(&mut t, "m1");
        let b = start_task(&mut t, "m1");
        assert_eq!(a, b);
        assert_eq!(calls.borrow().len(), 1, "a retry must not open a second Fin conversation");
    }

    /// Fin start + reply (conversation mode) and ask (stateless mode) bodies, for `extra`.
    fn fin_bodies(extra: Value) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let (mut t, calls) = tester(extra.clone());
        let id = start_task(&mut t, "m1");
        inject(&mut t, &id, 1_000, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
        t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        out.extend(calls.borrow().iter().cloned());
        let mut ask = extra;
        ask["mode"] = json!("stateless-ask");
        let (mut t, calls) = tester(ask);
        start_task(&mut t, "m3");
        out.extend(calls.borrow().iter().cloned());
        let paths: Vec<&str> = out.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, ["/fin/start", "/fin/reply", "/fin/ask"]);
        out
    }

    #[test]
    fn unset_response_format_is_omitted_from_request_bodies() {
        for (path, body) in fin_bodies(json!({})) {
            assert!(body.get("response_format").is_none(), "{path} sent response_format: {body}");
        }
    }

    #[test]
    fn configured_html_is_sent() {
        for (path, body) in fin_bodies(json!({"responseFormat": "html"})) {
            assert_eq!(body["response_format"], "html", "{path}");
        }
        for (path, body) in fin_bodies(json!({"responseFormat": "markdown"})) {
            assert_eq!(body["response_format"], "markdown", "{path}");
        }
    }

    #[test]
    fn followup_uses_reply_endpoint() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        inject(&mut t, &id, 1_000, status_event(FinStatus::AwaitingUserReply));
        let r = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&r)["result"]), "TASK_STATE_INPUT_REQUIRED");

        t.sleep(Duration::from_secs(5));
        let r = t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        let b = body(&r);
        assert_eq!(b["result"]["task"]["id"], id.as_str());
        assert_eq!(state_of(&b["result"]["task"]), "TASK_STATE_WORKING");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, "/fin/reply");
        assert_eq!(calls[1].1["conversation_id"], id.as_str());
    }

    #[test]
    fn retried_followup_same_message_id_calls_fin_once() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        inject(&mut t, &id, 1_000, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
        let first = t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        assert_eq!(body(&first)["result"]["task"]["id"], id.as_str());
        // A retry while Fin is still working returns the task, not an error ...
        let retry = t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        assert_eq!(body(&retry)["result"]["task"]["id"], id.as_str(), "{}", body(&retry));
        // ... and so does one after Fin asked for input again: Fin is not called a second time.
        inject(&mut t, &id, 4_000_000_000_000, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
        let retry = t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        assert_eq!(state_of(&body(&retry)["result"]["task"]), "TASK_STATE_INPUT_REQUIRED");
        assert_eq!(calls_to(&calls, "/fin/reply").len(), 1);
        // A new messageId is a new turn.
        t.request(rpc("SendMessage", send_params("m3", Some(&id), true)));
        assert_eq!(calls_to(&calls, "/fin/reply").len(), 2);
    }

    #[test]
    fn followup_while_working_is_rejected() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        let r = t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        assert_eq!(rpc_error_code(&r), -32004);
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn terminal_task_followup_rejected() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        inject(&mut t, &id, 1_000, status_event(FinStatus::Complete));
        t.sleep(Duration::from_secs(5));
        let r = t.request(rpc("SendMessage", send_params("m2", Some(&id), true)));
        assert_eq!(rpc_error_code(&r), -32004);
        assert_eq!(body(&r)["error"]["data"][0]["metadata"]["detail"], "task is in a terminal state");
        assert_eq!(calls.borrow().len(), 1, "no Fin call for a terminal task");
    }

    #[test]
    fn other_users_task_is_task_not_found() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        for req in [
            rpc_as(Some("bob"), "GetTask", json!({"id": id})),
            rpc_as(Some("bob"), "CancelTask", json!({"id": id})),
            rpc_as(Some("bob"), "SendMessage", send_params("m2", Some(&id), true)),
            rpc("GetTask", json!({"id": "no-such-task"})),
        ] {
            let r = t.request(req);
            assert_eq!(rpc_error_code(&r), -32001);
        }
        assert_eq!(calls.borrow().len(), 1);
        // Bob's cancel attempt changed nothing.
        let r = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&r)["result"]), "TASK_STATE_WORKING");
    }

    #[test]
    fn cancel_marks_canceled_and_is_idempotent() {
        let (mut t, _) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        for _ in 0..2 {
            let r = t.request(rpc("CancelTask", json!({"id": id})));
            let b = body(&r);
            assert_eq!(state_of(&b["result"]), "TASK_STATE_CANCELED", "{b}");
        }
        let r = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&r)["result"]), "TASK_STATE_CANCELED");
    }

    #[test]
    fn completed_task_is_not_cancelable() {
        let (mut t, _) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        inject(&mut t, &id, 1_000, status_event(FinStatus::Complete));
        let r = t.request(rpc("CancelTask", json!({"id": id})));
        assert_eq!(rpc_error_code(&r), -32002);
    }

    #[test]
    fn missing_identity_rejected_invalid_params() {
        let (mut t, calls) = tester(json!({}));
        let r = t.request(rpc_as(None, "SendMessage", send_params("m1", None, true)));
        assert_eq!(rpc_error_code(&r), -32602);
        assert_eq!(body(&r)["id"], 1);
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn conversation_cap_blocks_when_exceeded() {
        let (mut t, calls) = tester(json!({"maxNewConvPerUserHour": 1}));
        start_task(&mut t, "m1");
        let r = t.request(rpc("SendMessage", send_params("m2", None, true)));
        assert_eq!(rpc_error_code(&r), -32029);
        // Other users have their own budget.
        start_task_as(&mut t, "bob", "m3");
        // HTTP+JSON: native 429 with a Retry-After header.
        let r = t.request(
            UnitHttpRequest::post()
                .with_path("/message:send")
                .with_header("a2a-version", "1.0")
                .with_header("x-user-id", "alice")
                .with_body(send_params("m4", None, true).to_string()),
        );
        assert_eq!(r.status_code(), 429);
        let retry: u32 = r.header("retry-after").expect("retry-after header").parse().unwrap();
        assert!((1..=3600).contains(&retry));
        assert_eq!(calls.borrow().len(), 2);
    }

    fn principal(p: &str) -> pdk::authentication::AuthenticationData {
        pdk::authentication::AuthenticationData { principal: Some(p.to_string()), ..Default::default() }
    }

    /// Default config (no `userIdExpr` override): the caller is the authentication principal.
    fn default_identity_tester() -> (UnitTest, Calls) {
        let (b, calls) = builder_with(json!({}), Rc::new(echo_ack));
        let b = b.with_config(
            json!({"accessToken": TOKEN, "webhookSecret": "whsec-123", "maxBlockMs": 2000, "pollIntervalMs": 500})
                .to_string(),
        );
        (b.with_entrypoint(crate::configure), calls)
    }

    #[test]
    fn principal_default_resolves_caller_and_ignores_header() {
        let (mut t, calls) = default_identity_tester();
        let r = t.request(
            rpc_as(None, "SendMessage", send_params("m1", None, true))
                .with_header("x-user-id", "mallory")
                .with_authentication_data(principal("alice")),
        );
        assert!(body(&r)["result"].is_object(), "{}", body(&r));
        let seen = calls.borrow();
        assert!(!seen.is_empty(), "no Fin call was made");
        assert!(seen.iter().all(|(_, b)| b.is_null() || b["user"]["id"] == "alice"), "{seen:?}");
    }

    #[test]
    fn principal_default_rejects_spoofed_header_without_principal() {
        let (mut t, calls) = default_identity_tester();
        let r = t.request(rpc_as(Some("mallory"), "SendMessage", send_params("m1", None, true)));
        assert_eq!(rpc_error_code(&r), -32602);
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn principal_default_rejects_http_json_without_principal() {
        let (mut t, calls) = default_identity_tester();
        let r = t.request(
            UnitHttpRequest::post()
                .with_path("/message:send")
                .with_header("a2a-version", "1.0")
                .with_header("content-type", "application/json")
                .with_header("x-user-id", "mallory")
                .with_body(send_params("m1", None, true).to_string()),
        );
        assert_eq!(r.status_code(), 400);
        assert!(calls.borrow().is_empty());
    }

    /// Ruling I4 under the new default: the public card and the signed webhook need no principal.
    #[test]
    fn principal_default_leaves_card_and_webhook_unauthenticated() {
        let (mut t, _) = default_identity_tester();
        let card = t.request(card_request());
        assert_eq!(card.status_code(), 200, "card needs no principal");
        let payload = json!({
            "event_name": "fin_status_updated", "conversation_id": "c1",
            "status": "complete", "created_at_ms": 5
        })
        .to_string();
        assert_eq!(t.request(webhook_req(&payload, Some(webhook_sig(&payload)))).status_code(), 200);
        assert_eq!(t.request(webhook_req(&payload, None)).status_code(), 401);
    }

    fn fin_429(_path: &str, _body: &Value) -> UnitHttpResponse {
        UnitHttpResponse::new(429).with_header("retry-after", "7").with_body(r#"{"type":"error.list"}"#)
    }

    #[test]
    fn fin_429_maps_to_rate_limited_with_retry_after() {
        let (mut t, _) = tester_with(json!({}), Rc::new(fin_429));
        let r = t.request(rpc("SendMessage", send_params("m1", None, true)));
        assert_eq!(rpc_error_code(&r), -32029);
        assert_eq!(body(&r)["error"]["data"][0]["metadata"]["retryAfterSeconds"], "7");
        assert_eq!(r.header("retry-after"), Some("7"));

        let r = t.request(
            UnitHttpRequest::post()
                .with_path("/message:send")
                .with_header("a2a-version", "1.0")
                .with_header("x-user-id", "alice")
                .with_body(send_params("m2", None, true).to_string()),
        );
        assert_eq!(r.status_code(), 429);
        assert_eq!(r.header("retry-after"), Some("7"));
        assert_eq!(body(&r)["error"]["status"], "RESOURCE_EXHAUSTED");
    }

    fn fin_status(status: u32) -> Responder {
        Rc::new(move |_p: &str, _b: &Value| {
            UnitHttpResponse::new(status).with_body(format!(r#"{{"leaked-body":"{TOKEN}"}}"#))
        })
    }

    #[test]
    fn fin_errors_map_without_leaking_upstream_detail() {
        for (status, code) in [(401, -32603), (403, -32603), (404, -32001), (500, -32603)] {
            let (mut t, _) = tester_with(json!({}), fin_status(status));
            let r = t.request(rpc("SendMessage", send_params("m1", None, true)));
            assert_eq!(rpc_error_code(&r), code, "Fin {status}");
            let text = String::from_utf8_lossy(r.body()).to_string();
            assert!(!text.contains("leaked-body") && !text.contains(TOKEN), "Fin {status} leaked: {text}");
        }
        let (mut t, _) = tester_with(json!({}), fin_status(401));
        let r = t.request(rpc("SendMessage", send_params("m1", None, true)));
        assert_eq!(body(&r)["error"]["data"][0]["reason"], "UPSTREAM_AUTH_FAILED");
    }

    fn ack_without_id(_path: &str, _body: &Value) -> UnitHttpResponse {
        UnitHttpResponse::new(200).with_body(r#"{"status":"thinking"}"#)
    }

    #[test]
    fn ack_without_conversation_id_uses_minted_id() {
        let (mut t, calls) = tester_with(json!({}), Rc::new(ack_without_id));
        let id = start_task(&mut t, "m1");
        assert_eq!(calls.borrow()[0].1["conversation_id"], id.as_str());
        let r = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&r)["result"]), "TASK_STATE_WORKING");
    }

    #[test]
    fn ack_with_different_conversation_id_is_refused_and_writes_nothing() {
        let responder: Responder = Rc::new(|_: &str, _: &Value| {
            UnitHttpResponse::new(200).with_body(r#"{"conversation_id":"someone-elses-conv","status":"thinking"}"#)
        });
        let (mut t, calls) = tester_with(json!({}), responder);
        let r = t.request(rpc("SendMessage", send_params("m1", None, true)));
        assert_eq!(rpc_error_code(&r), -32603);
        assert_eq!(body(&r)["error"]["data"][0]["reason"], "UPSTREAM_PROTOCOL");
        assert_eq!(body(&r)["error"]["data"][0]["domain"], "fin-agent-a2a-bridge");
        let minted = calls.borrow()[0].1["conversation_id"].as_str().unwrap_or_default().to_string();
        for id in [minted.as_str(), "someone-elses-conv"] {
            assert_eq!(rpc_error_code(&t.request(rpc("GetTask", json!({"id": id})))), -32001, "{id}");
        }
        let list = t.request(rpc("ListTasks", json!({})));
        assert_eq!(body(&list)["result"]["tasks"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn list_tasks_scoped_to_caller() {
        let (mut t, _) = tester(json!({}));
        let a1 = start_task(&mut t, "m1");
        t.sleep(Duration::from_secs(1));
        let a2 = start_task(&mut t, "m2");
        let bob = start_task_as(&mut t, "bob", "m1");
        assert_ne!(a1, bob);

        let r = t.request(rpc("ListTasks", json!({})));
        let b = body(&r);
        let ids: Vec<&str> = b["result"]["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![a2.as_str(), a1.as_str()], "caller's tasks, most recent first");
        assert_eq!(b["result"]["totalSize"], 2);
        assert_eq!(b["result"]["nextPageToken"], "");

        let r = t.request(rpc("ListTasks", json!({"pageSize": 1})));
        let b = body(&r);
        assert_eq!(b["result"]["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(b["result"]["nextPageToken"], "1");
        let r = t.request(rpc("ListTasks", json!({"pageSize": 1, "pageToken": "1"})));
        assert_eq!(body(&r)["result"]["tasks"][0]["id"], a1.as_str());

        // HTTP+JSON: GET /tasks with query filters.
        let r = t.request(
            UnitHttpRequest::get()
                .with_path(format!("/tasks?contextId={a1}&status=TASK_STATE_WORKING"))
                .with_header("a2a-version", "1.0")
                .with_header("x-user-id", "alice"),
        );
        assert_eq!(r.status_code(), 200);
        let b = body(&r);
        assert_eq!(b["totalSize"], 1);
        assert_eq!(b["tasks"][0]["id"], a1.as_str());

        // pageSize is clamped to 1..=100, never rejected.
        let r = t.request(rpc("ListTasks", json!({"pageSize": 0})));
        assert_eq!(r.status_code(), 200);
        assert_eq!(body(&r)["result"]["pageSize"], 1);
        let r = t.request(rpc("ListTasks", json!({"pageSize": 100000})));
        assert_eq!(body(&r)["result"]["pageSize"], 100);
    }

    #[test]
    fn list_tasks_pages_before_loading_and_filters_status_within_page() {
        let (mut t, _) = tester(json!({}));
        let ids: Vec<String> = (0..5).map(|i| start_task(&mut t, &format!("m{i}"))).collect();
        inject(&mut t, &ids[3], 1_000, status_event(FinStatus::AwaitingUserReply));
        let r = t.request(rpc("ListTasks", json!({"pageSize": 2})));
        let b = body(&r);
        let got: Vec<&str> = b["result"]["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(got, vec![ids[4].as_str(), ids[3].as_str()], "newest indexed first");
        assert_eq!(b["result"]["totalSize"], 5);
        assert_eq!(b["result"]["nextPageToken"], "2");
        // The status filter applies within the page of ids: page 1 holds only ids[3].
        let r = t.request(rpc("ListTasks", json!({"pageSize": 2, "status": "TASK_STATE_INPUT_REQUIRED"})));
        let b = body(&r);
        assert_eq!(b["result"]["tasks"].as_array().map(Vec::len), Some(1));
        assert_eq!(b["result"]["tasks"][0]["id"], ids[3].as_str());
        assert_eq!(b["result"]["nextPageToken"], "2");
    }

    #[test]
    fn rest_get_task_returns_the_task() {
        let (mut t, _) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        let get = |user: &str| {
            UnitHttpRequest::get()
                .with_path(format!("/tasks/{id}?historyLength=0"))
                .with_header("a2a-version", "1.0")
                .with_header("x-user-id", user)
        };
        let r = t.request(get("alice"));
        assert_eq!(r.status_code(), 200);
        let b = body(&r);
        assert_eq!(b["id"], id.as_str());
        assert!(b.get("history").is_none(), "historyLength=0 drops history");
        assert_eq!(t.request(get("bob")).status_code(), 404);
    }

    #[test]
    fn oversize_a2a_body_rejected_before_parse() {
        let (mut t, calls) = tester(json!({}));
        let big = vec![b'x'; crate::guard::MAX_A2A_BODY_BYTES + 1];
        let r = t.request(
            UnitHttpRequest::post()
                .with_path("/")
                .with_header("a2a-version", "1.0")
                .with_header("x-user-id", "alice")
                .with_body(big),
        );
        assert_eq!(rpc_error_code(&r), -32600);
        assert_eq!(body(&r)["error"]["data"][0]["reason"], "PAYLOAD_TOO_LARGE");
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn empty_body_is_parse_error() {
        let (mut t, _) = tester(json!({}));
        let r = t.request(
            UnitHttpRequest::post().with_path("/").with_header("a2a-version", "1.0").with_header("x-user-id", "alice"),
        );
        assert_eq!(rpc_error_code(&r), -32700);
    }

    #[test]
    fn legacy_method_gated_by_version() {
        let (mut t, _) = tester(json!({}));
        let legacy = json!({"jsonrpc": "2.0", "id": 42, "method": "message/send", "params": {}}).to_string();
        let r = t.request(UnitHttpRequest::post().with_path("/").with_header("x-user-id", "alice").with_body(legacy.clone()));
        assert_eq!(rpc_error_code(&r), -32009);
        assert_eq!(body(&r)["id"], 42);
        let r = t.request(
            UnitHttpRequest::post()
                .with_path("/")
                .with_header("a2a-version", "1.0")
                .with_header("x-user-id", "alice")
                .with_body(legacy),
        );
        assert_eq!(rpc_error_code(&r), -32601);
        assert_eq!(body(&r)["id"], 42);
    }

    #[test]
    fn version_required_for_v1_methods() {
        let (mut t, calls) = tester(json!({}));
        let req = UnitHttpRequest::post()
            .with_path("/")
            .with_header("x-user-id", "alice")
            .with_body(json!({"jsonrpc": "2.0", "id": 3, "method": "GetTask", "params": {"id": "x"}}).to_string());
        let r = t.request(req);
        assert_eq!(rpc_error_code(&r), -32009);
        // The query-parameter form is accepted too.
        let r = t.request(
            UnitHttpRequest::get().with_path("/tasks/x?A2A-Version=1.0").with_header("x-user-id", "alice"),
        );
        assert_eq!(r.status_code(), 404);
        assert!(calls.borrow().is_empty());
    }

    /// The JSON payload of every `data:` frame in an SSE body.
    fn frames(r: &UnitHttpResponse) -> Vec<Value> {
        assert_eq!(r.status_code(), 200);
        assert_eq!(r.header("content-type"), Some("text/event-stream"));
        assert_eq!(r.header("cache-control"), Some("no-cache"));
        let text = String::from_utf8_lossy(r.body()).to_string();
        assert!(text.is_empty() || text.ends_with("\n\n"), "frames end with a blank line: {text:?}");
        text.split("\n\n")
            .filter(|f| !f.is_empty())
            .map(|f| {
                let data = f.strip_prefix("data: ").unwrap_or_else(|| panic!("not a data frame: {f}"));
                serde_json::from_str(data).unwrap_or_else(|_| panic!("frame is not JSON: {data}"))
            })
            .collect()
    }

    /// Frame payloads with the JSON-RPC envelope removed.
    fn results(frames: &[Value]) -> Vec<Value> {
        frames.iter().map(|f| f.get("result").cloned().unwrap_or_else(|| f.clone())).collect()
    }

    fn kinds(results: &[Value]) -> Vec<String> {
        results
            .iter()
            .map(|r| r.as_object().and_then(|o| o.keys().next().cloned()).unwrap_or_default())
            .collect()
    }

    fn complete_reply() -> EventKind {
        EventKind::Replied {
            body: "It ships tomorrow.".into(),
            format: "markdown".into(),
            sources: vec![],
            status: Some(FinStatus::Complete),
        }
    }

    fn stream_req(message_id: &str) -> UnitHttpRequest {
        rpc("SendStreamingMessage", send_params(message_id, None, false))
    }

    /// A completed task for alice, ready to stream.
    fn completed_task(t: &mut UnitTest) -> String {
        let id = start_task(t, "m1");
        inject(t, &id, 4_000_000_000_000, complete_reply());
        id
    }

    // Streaming tests reuse a task opened with `returnImmediately` (retry of the same
    // messageId, no Fin call) for the same pdk-unit reason as `open_then_retry`.
    #[test]
    fn streaming_returns_task_artifact_status_sequence_in_one_body() {
        let (mut t, _) = tester(json!({}));
        completed_task(&mut t);
        let r = t.request(stream_req("m1"));
        let res = results(&frames(&r));
        assert_eq!(kinds(&res), ["task", "artifactUpdate", "statusUpdate"]);
        assert!(res[0]["task"]["artifacts"].as_array().map_or(true, Vec::is_empty), "initial Task carries no artifacts");
        assert_eq!(res[1]["artifactUpdate"]["artifact"]["parts"][0]["text"], "It ships tomorrow.");
        assert_eq!(res[2]["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED");
    }

    #[test]
    fn jsonrpc_frames_carry_id() {
        let (mut t, _) = tester(json!({}));
        completed_task(&mut t);
        let fr = frames(&t.request(stream_req("m1")));
        assert_eq!(fr.len(), 3);
        for f in &fr {
            assert_eq!(f["jsonrpc"], "2.0");
            assert_eq!(f["id"], 1);
            assert!(f["result"].is_object());
        }
    }

    #[test]
    fn http_json_frames_have_no_envelope() {
        let (mut t, _) = tester(json!({}));
        completed_task(&mut t);
        let r = t.request(rest("POST", "/message:stream", "alice", Some(send_params("m1", None, false))));
        let fr = frames(&r);
        assert_eq!(kinds(&fr), ["task", "artifactUpdate", "statusUpdate"]);
        for f in &fr {
            assert!(f.get("jsonrpc").is_none() && f.get("result").is_none() && f.get("id").is_none(), "{f}");
        }
    }

    #[test]
    fn subscribe_on_terminal_task_is_unsupported_operation() {
        let (mut t, _) = tester(json!({}));
        let id = completed_task(&mut t);
        let r = t.request(rpc("SubscribeToTask", json!({"id": id})));
        assert_eq!(rpc_error_code(&r), -32004);
        let r = t.request(rest("POST", &format!("/tasks/{id}:subscribe"), "alice", None));
        assert_eq!(r.status_code(), 400);
    }

    #[test]
    fn subscribe_waits_until_settled_or_budget() {
        let (mut t, _) = tester(json!({"maxBlockMs": 60000}));
        let id = start_task(&mut t, "m1");
        let mut pending = t.request_partial(rpc("SubscribeToTask", json!({"id": id})));
        for _ in 0..3 {
            assert!(pending.poll().is_pending(), "must wait while the task is working");
            t.tick();
        }
        inject(&mut t, &id, 4_000_000_000_000, complete_reply());
        let mut ticks = 0;
        let r = loop {
            if let Poll::Ready(r) = pending.poll() {
                break r;
            }
            assert!(ticks < 10, "must finish soon after the event");
            t.tick();
            ticks += 1;
        };
        let res = results(&frames(&r));
        // Snapshot (WORKING), then the delta: the new artifact and the state change.
        assert_eq!(kinds(&res), ["task", "statusUpdate", "artifactUpdate", "statusUpdate"]);
        assert_eq!(res[0]["task"]["status"]["state"], "TASK_STATE_WORKING");
        assert_eq!(res[3]["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED");

        // An INPUT_REQUIRED task is already settled: just the snapshot, no wait.
        let (mut t, _) = tester(json!({"maxBlockMs": 60000}));
        let id = start_task(&mut t, "m2");
        inject(&mut t, &id, 4_000_000_000_000, status_event(FinStatus::AwaitingUserReply));
        let (r, ticks) = drive(&mut t, rpc("SubscribeToTask", json!({"id": id})));
        assert!(ticks <= 1, "settled task must not wait, ticked {ticks}");
        let res = results(&frames(&r));
        assert_eq!(kinds(&res), ["task", "statusUpdate"]);
        assert_eq!(res[0]["task"]["status"]["state"], "TASK_STATE_INPUT_REQUIRED");
    }

    #[test]
    fn subscribe_is_owner_scoped() {
        let (mut t, _) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        let r = t.request(rpc_as(Some("bob"), "SubscribeToTask", json!({"id": id})));
        assert_eq!(rpc_error_code(&r), -32001);
        let r = t.request(rpc("SubscribeToTask", json!({"id": "no-such-task"})));
        assert_eq!(rpc_error_code(&r), -32001);
        let r = t.request(rest("POST", &format!("/tasks/{id}:subscribe"), "bob", None));
        assert_eq!(r.status_code(), 404);
    }

    #[test]
    fn streaming_precondition_error_is_plain_error_response() {
        let (mut t, calls) = tester(json!({}));
        let r = t.request(rpc("SendStreamingMessage", json!({"message": {"messageId": "m1", "role": "ROLE_AGENT", "parts": [{"text": "x"}]}})));
        assert_ne!(r.header("content-type"), Some("text/event-stream"));
        assert_eq!(rpc_error_code(&r), -32602);
        let r = t.request(rest("POST", "/message:stream", "alice", Some(json!({}))));
        assert_eq!(r.status_code(), 400);
        assert_ne!(r.header("content-type"), Some("text/event-stream"));
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn streaming_send_waits_for_the_window_not_max_block() {
        // Opened without Fin (returnImmediately), then streamed on a retry of the same
        // messageId, which reuses the task and runs the wait. The wait must be the 10 s
        // window: not 0, not maxBlockMs (60 s).
        let (mut t, calls) = tester(json!({"maxBlockMs": 60000}));
        let id = start_task(&mut t, "m1");
        let (r, ticks) = drive(&mut t, stream_req("m1"));
        assert!((15..40).contains(&ticks), "expected about 10 s of waiting at 500 ms per tick, ticked {ticks}");
        let res = results(&frames(&r));
        assert_eq!(kinds(&res), ["task", "statusUpdate"]);
        assert_eq!(res[0]["task"]["id"], id.as_str());
        assert_eq!(res[1]["statusUpdate"]["status"]["state"], "TASK_STATE_WORKING");
        assert_eq!(calls.borrow().len(), 1, "the retry makes no second Fin call");
    }

    #[test]
    fn return_immediately_returns_snapshot_only() {
        let (mut t, calls) = tester(json!({"maxBlockMs": 60000}));
        let (r, ticks) = drive(&mut t, rpc("SendStreamingMessage", send_params("m1", None, true)));
        assert!(ticks <= 1, "returnImmediately must not wait, ticked {ticks}");
        let res = results(&frames(&r));
        assert_eq!(kinds(&res), ["task", "statusUpdate"]);
        assert_eq!(res[1]["statusUpdate"]["status"]["state"], "TASK_STATE_WORKING");
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn window_is_capped_by_max_block() {
        // maxBlockMs (1 s) is below the 10 s window, so the wait ends after about 1 s.
        let (mut t, _) = tester(json!({"maxBlockMs": 1000}));
        let id = start_task(&mut t, "m1");
        let (r, ticks) = drive(&mut t, rpc("SubscribeToTask", json!({"id": id})));
        assert!(ticks >= 2 && ticks < 8, "expected about 1 s of waiting, ticked {ticks}");
        let res = results(&frames(&r));
        assert_eq!(kinds(&res), ["task", "statusUpdate"]);
        // With a large maxBlockMs the window itself caps the wait.
        let (mut t, _) = tester(json!({"maxBlockMs": 60000}));
        let id = start_task(&mut t, "m1");
        let (_, ticks) = drive(&mut t, rpc("SubscribeToTask", json!({"id": id})));
        assert!(ticks >= 15 && ticks < 40, "expected about 10 s of waiting, ticked {ticks}");
    }

    fn webhook_sig(body: &str) -> String {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"whsec-123").expect("key");
        mac.update(body.as_bytes());
        mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn webhook_req(body: &str, sig: Option<String>) -> UnitHttpRequest {
        let mut req = UnitHttpRequest::post().with_path("/fin/webhook").with_body(body.to_string());
        if let Some(s) = sig {
            req = req.with_header("x-fin-agent-api-webhook-signature", &s);
        }
        req
    }

    /// Request-phase path on local storage (test-build `open_storage`): covers routing and
    /// the signature gate, not the remote-storage production composition. The webhook has
    /// no `A2A-Version` header and no caller identity, yet is accepted; a bad signature is
    /// 401 and never reaches Fin.
    #[test]
    fn webhook_path_bypasses_a2a_version_gate() {
        let (mut t, calls) = tester(json!({}));
        let payload = json!({
            "event_name": "fin_status_updated", "conversation_id": "c1",
            "status": "complete", "created_at_ms": 5
        })
        .to_string();
        let r = t.request(webhook_req(&payload, Some(webhook_sig(&payload))));
        assert_eq!(r.status_code(), 200);
        assert_eq!(body(&r), json!({"ok": true}));
        assert_eq!(t.request(webhook_req(&payload, None)).status_code(), 401);
        assert_eq!(t.request(webhook_req(&payload, Some("00".into()))).status_code(), 401);
        assert!(calls.borrow().is_empty(), "the webhook never calls Fin");
    }

    /// Request-phase path on local storage: a webhook event lands in the store and moves a
    /// task started over A2A (end to end through the real route, not the test hook).
    #[test]
    fn webhook_event_moves_a_task_end_to_end() {
        let (mut t, _) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        let payload = json!({
            "event_name": "fin_replied", "conversation_id": id, "status": "complete",
            "message": {"body": "hello"}, "created_at_ms": 4_000_000_000_000u64
        })
        .to_string();
        assert_eq!(t.request(webhook_req(&payload, Some(webhook_sig(&payload)))).status_code(), 200);
        let r = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&r)["result"]), "TASK_STATE_COMPLETED");
    }

    #[test]
    fn oversize_webhook_declared_length_413() {
        let (mut t, _) = tester(json!({}));
        let big = "x".repeat(crate::handlers::webhook::MAX_WEBHOOK_BODY_BYTES + 1);
        assert_eq!(t.request(webhook_req(&big, None)).status_code(), 413);
    }

    // ---- Push notifications (Task 10) ----------------------------------------------------

    /// One push the mock receivers saw.
    #[derive(Debug, Clone)]
    struct Push {
        host: &'static str,
        path: String,
        authorization: Option<String>,
        token: Option<String>,
        body: Value,
    }

    type Pushes = Rc<RefCell<Vec<Push>>>;

    const HOOKS: &str = "hooks.example.com";
    const FAILING: &str = "err.example.com";
    /// Allow-listed (so registered) but with no mock behind it: dispatch fails like an
    /// unreachable host.
    const DOWN: &str = "down.example.com";

    /// Fin plus push receivers: `hooks.example.com` answers 200, `err.example.com` 500.
    fn push_tester() -> (UnitTest, Pushes) {
        let pushes: Pushes = Rc::new(RefCell::new(Vec::new()));
        let (mut builder, _) = builder_with(json!({"pushAllowedHosts": [HOOKS, FAILING, DOWN]}), Rc::new(echo_ack));
        for (host, status) in [(HOOKS, 200), (FAILING, 500)] {
            let seen = pushes.clone();
            builder = builder.with_http_upstream_from_authority(host, move |req: UnitHttpRequest| {
                seen.borrow_mut().push(Push {
                    host,
                    path: req.header(":path").unwrap_or_default().to_string(),
                    authorization: header(&req, "authorization").map(str::to_owned),
                    token: header(&req, "x-a2a-notification-token").map(str::to_owned),
                    body: serde_json::from_slice(req.body()).unwrap_or(Value::Null),
                });
                UnitHttpResponse::new(status)
            });
        }
        (builder.with_entrypoint(crate::configure), pushes)
    }

    fn rest(method: &str, path: &str, user: &str, body: Option<Value>) -> UnitHttpRequest {
        let req = match method {
            "POST" => UnitHttpRequest::post(),
            "DELETE" => UnitHttpRequest::delete(),
            _ => UnitHttpRequest::get(),
        };
        let mut req = req.with_path(path).with_header("a2a-version", "1.0").with_header("x-user-id", user);
        if let Some(b) = body {
            req = req.with_header("content-type", "application/json").with_body(b.to_string());
        }
        req
    }

    fn create_push(t: &mut UnitTest, task: &str, id: &str, url: &str, extra: Value) {
        let mut params = json!({"taskId": task, "id": id, "url": url});
        if let (Some(p), Some(more)) = (params.as_object_mut(), extra.as_object()) {
            p.extend(more.clone());
        }
        let r = t.request(rpc("CreateTaskPushNotificationConfig", params));
        assert_eq!(body(&r)["result"]["id"], id, "create {id}: {}", body(&r));
    }

    fn replied_webhook(task: &str, created_at_ms: u64) -> UnitHttpRequest {
        let payload = json!({
            "event_name": "fin_replied", "conversation_id": task, "status": "complete",
            "message": {"body": "hello"}, "created_at_ms": created_at_ms
        })
        .to_string();
        webhook_req(&payload, Some(webhook_sig(&payload)))
    }

    /// Request-phase path on local storage (test-build `open_storage`); the remote-storage
    /// composition is Task 13's hard gate.
    #[test]
    fn create_get_list_delete_push_config_both_bindings() {
        let (mut t, pushes) = push_tester();
        let id = start_task(&mut t, "m1");
        let base = format!("/tasks/{id}/pushNotificationConfigs");

        // Create: JSON-RPC and HTTP+JSON. Secrets never come back.
        let r = t.request(rpc(
            "CreateTaskPushNotificationConfig",
            json!({"taskId": id, "id": "c1", "url": "https://hooks.example.com/a2a", "token": "tok-1"}),
        ));
        let created = &body(&r)["result"];
        assert_eq!((created["id"].as_str(), created["taskId"].as_str()), (Some("c1"), Some(id.as_str())));
        assert!(created.get("token").is_none());
        let r = t.request(rest(
            "POST",
            &base,
            "alice",
            Some(json!({"id": "c2", "url": "https://hooks.example.com/b", "authentication": {"scheme": "Bearer", "credentials": "cr-2"}})),
        ));
        assert_eq!(r.status_code(), 200);
        let b = body(&r);
        assert_eq!((b["id"].as_str(), b["authentication"]["scheme"].as_str()), (Some("c2"), Some("Bearer")));
        assert!(!b.to_string().contains("cr-2"));

        // List and Get on both bindings.
        let r = t.request(rpc("ListTaskPushNotificationConfigs", json!({"taskId": id})));
        assert_eq!(body(&r)["result"]["configs"].as_array().map(Vec::len), Some(2));
        let r = t.request(rest("GET", &base, "alice", None));
        assert_eq!(r.status_code(), 200);
        assert_eq!(body(&r)["configs"].as_array().map(Vec::len), Some(2));
        let r = t.request(rpc("GetTaskPushNotificationConfig", json!({"taskId": id, "id": "c2"})));
        assert_eq!(body(&r)["result"]["url"], "https://hooks.example.com/b");
        let r = t.request(rest("GET", &format!("{base}/c1"), "alice", None));
        assert_eq!((r.status_code(), body(&r)["url"].as_str()), (200, Some("https://hooks.example.com/a2a")));
        assert!(!String::from_utf8_lossy(r.body()).contains("tok-1"));

        // Delete on both bindings; then nothing is listed.
        let r = t.request(rpc("DeleteTaskPushNotificationConfig", json!({"taskId": id, "id": "c1"})));
        assert_eq!(body(&r)["result"], json!({}));
        let r = t.request(rest("DELETE", &format!("{base}/c2"), "alice", None));
        assert_eq!((r.status_code(), body(&r)), (200, json!({})));
        let r = t.request(rpc("ListTaskPushNotificationConfigs", json!({"taskId": id})));
        assert_eq!(body(&r)["result"]["configs"], json!([]));
        assert_eq!(t.request(rest("GET", &format!("{base}/c1"), "alice", None)).status_code(), 404);

        // A refused URL is InvalidParams on both bindings, with a fixed message.
        let r = t.request(rpc(
            "CreateTaskPushNotificationConfig",
            json!({"taskId": id, "url": "https://169.254.169.254/latest", "token": "tok-x"}),
        ));
        assert_eq!(rpc_error_code(&r), -32602);
        assert!(!String::from_utf8_lossy(r.body()).contains("tok-x"));
        let r = t.request(rest("POST", &base, "alice", Some(json!({"url": "https://not-listed.example.com/a"}))));
        assert_eq!(r.status_code(), 400);
        assert!(!String::from_utf8_lossy(r.body()).contains("not-listed"));
        assert!(pushes.borrow().is_empty(), "config methods never push");
    }

    /// Request-phase path on local storage; the remote-storage composition is Task 13's.
    #[test]
    fn webhook_event_triggers_one_push_per_config() {
        let (mut t, pushes) = push_tester();
        let id = start_task(&mut t, "m1");
        create_push(&mut t, &id, "c1", "https://hooks.example.com/a2a?k=v", json!({"token": "tok-1"}));
        create_push(
            &mut t,
            &id,
            "c2",
            "https://hooks.example.com/other",
            json!({"authentication": {"scheme": "Bearer", "credentials": "cr-2"}}),
        );
        create_push(&mut t, &id, "c3", "https://hooks.example.com/gone", json!({}));
        let r = t.request(rpc("DeleteTaskPushNotificationConfig", json!({"taskId": id, "id": "c3"})));
        assert_eq!(body(&r)["result"], json!({}));

        let r = t.request(replied_webhook(&id, 4_000_000_000_000));
        assert_eq!((r.status_code(), body(&r)), (200, json!({"ok": true})));

        let seen = pushes.borrow();
        assert_eq!(seen.len(), 2, "one push per live config, none for the tombstoned one: {seen:?}");
        let by_path = |p: &str| seen.iter().find(|x| x.path == p).unwrap_or_else(|| panic!("no push to {p}: {seen:?}"));
        let c1 = by_path("/a2a?k=v");
        assert_eq!((c1.token.as_deref(), c1.authorization.as_deref()), (Some("tok-1"), None));
        let c2 = by_path("/other");
        assert_eq!((c2.token.as_deref(), c2.authorization.as_deref()), (None, Some("Bearer cr-2")));
        for p in seen.iter() {
            assert_eq!(p.host, HOOKS);
            assert_eq!(p.body["statusUpdate"]["taskId"], id.as_str());
            assert_eq!(p.body["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED");
        }
    }

    /// Request-phase path on local storage; the remote-storage composition is Task 13's.
    #[test]
    fn duplicate_webhook_no_second_push() {
        let (mut t, pushes) = push_tester();
        let id = start_task(&mut t, "m1");
        create_push(&mut t, &id, "c1", "https://hooks.example.com/a2a", json!({}));
        assert_eq!(t.request(replied_webhook(&id, 4_000_000_000_000)).status_code(), 200);
        assert_eq!(t.request(replied_webhook(&id, 4_000_000_000_000)).status_code(), 200);
        assert_eq!(pushes.borrow().len(), 1, "a redelivered event sends no push");
        // A new event pushes again.
        assert_eq!(t.request(replied_webhook(&id, 4_000_000_000_001)).status_code(), 200);
        assert_eq!(pushes.borrow().len(), 2);
    }

    /// Request-phase path on local storage; the remote-storage composition is Task 13's.
    #[test]
    fn push_to_unreachable_url_does_not_fail_webhook() {
        let (mut t, pushes) = push_tester();
        let id = start_task(&mut t, "m1");
        create_push(&mut t, &id, "c1", "https://down.example.com/a2a", json!({"token": "tok-1"}));
        create_push(&mut t, &id, "c2", "https://err.example.com/a2a", json!({}));
        create_push(&mut t, &id, "c3", "https://hooks.example.com/a2a", json!({}));
        let r = t.request(replied_webhook(&id, 4_000_000_000_000));
        assert_eq!((r.status_code(), body(&r)), (200, json!({"ok": true})));
        let hosts: Vec<&str> = pushes.borrow().iter().map(|p| p.host).collect();
        assert!(hosts.contains(&HOOKS) && hosts.contains(&FAILING), "{hosts:?}");
        // The event is stored regardless of push outcomes.
        let r = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&r)["result"]), "TASK_STATE_COMPLETED");
    }

    /// Request-phase path on local storage. Another user's task is TaskNotFound for every
    /// push-config method, on both bindings.
    #[test]
    fn other_users_push_config_is_task_not_found() {
        let (mut t, _) = push_tester();
        let id = start_task(&mut t, "m1");
        create_push(&mut t, &id, "c1", "https://hooks.example.com/a2a", json!({}));
        for (method, params) in [
            ("CreateTaskPushNotificationConfig", json!({"taskId": id, "url": "https://hooks.example.com/x"})),
            ("GetTaskPushNotificationConfig", json!({"taskId": id, "id": "c1"})),
            ("ListTaskPushNotificationConfigs", json!({"taskId": id})),
            ("DeleteTaskPushNotificationConfig", json!({"taskId": id, "id": "c1"})),
        ] {
            assert_eq!(rpc_error_code(&t.request(rpc_as(Some("bob"), method, params))), -32001, "{method}");
        }
        let base = format!("/tasks/{id}/pushNotificationConfigs");
        assert_eq!(t.request(rest("GET", &base, "bob", None)).status_code(), 404);
        assert_eq!(t.request(rest("GET", &format!("{base}/c1"), "bob", None)).status_code(), 404);
        assert_eq!(t.request(rest("DELETE", &format!("{base}/c1"), "bob", None)).status_code(), 404);
        // Alice's config survived bob's delete attempts.
        let r = t.request(rpc("GetTaskPushNotificationConfig", json!({"taskId": id, "id": "c1"})));
        assert_eq!(body(&r)["result"]["id"], "c1");
    }
    // ---- Agent card and extended card (Task 11) -----------------------------------------
    // All of these run the request phase on local storage (test-build `open_storage`).
    // Remote-storage behavior of the card cache is Task 13's hard gate; the store layer
    // itself is covered against `FakeStorage` in `store::card`.

    const CARD_PATH: &str = "/.well-known/agent-card.json";

    /// Number of `/fin/capabilities` calls Fin has seen.
    fn capabilities_calls(calls: &Calls) -> usize {
        calls.borrow().iter().filter(|(p, _)| p == "/fin/capabilities").count()
    }

    /// The `user.id` in the body of the n-th capabilities call.
    fn capabilities_user(calls: &Calls, n: usize) -> Option<String> {
        let calls = calls.borrow();
        let (_, body) = calls.iter().filter(|(p, _)| p == "/fin/capabilities").nth(n)?;
        body["user"]["id"].as_str().map(str::to_owned)
    }

    /// The live-probed response (reply, ask, escalate) plus synthetic procedure entries.
    fn procedures_json(items: &[(&str, &str, &str)]) -> String {
        let fixed = |name: &str| json!({"name": name, "description": name, "endpoint": format!("/fin/{name}"), "method": "POST", "inputSchema": {}});
        let mut list = vec![fixed("reply"), fixed("ask"), fixed("escalate")];
        list.extend(items.iter().map(|(id, name, desc)| {
            json!({"name": name, "description": desc, "endpoint": format!("/fin/procedures/{id}/run"), "method": "POST", "inputSchema": {}})
        }));
        json!({"version": "2.18", "capabilities": list}).to_string()
    }

    fn capabilities_responder(payload: String) -> Responder {
        Rc::new(move |path: &str, _body: &Value| {
            assert_eq!(path, "/fin/capabilities", "unexpected Fin call");
            UnitHttpResponse::new(200).with_header("content-type", "application/json").with_body(payload.clone())
        })
    }

    fn card_request() -> UnitHttpRequest {
        UnitHttpRequest::get()
            .with_path(CARD_PATH)
            .with_header("host", "gw.example.com")
            .with_header("x-forwarded-proto", "https")
    }

    fn skill_ids(card: &Value) -> Vec<String> {
        card["skills"].as_array().map(|a| a.iter().filter_map(|s| s["id"].as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }

    fn get_card(t: &mut UnitTest) -> Value {
        let r = t.request(card_request());
        assert_eq!(r.status_code(), 200, "{}", String::from_utf8_lossy(r.body()));
        body(&r)
    }

    #[test]
    fn card_lists_ask_escalate_and_procedures() {
        let payload = procedures_json(&[("p1", "Refund", "Refund an order"), ("p-2", "Cancel", "Cancel an order")]);
        let (mut t, calls) = tester_with(json!({"discoveryUserId": "svc"}), capabilities_responder(payload));
        let card = get_card(&mut t);
        assert_eq!(skill_ids(&card), ["ask", "escalate", "run_procedure_p1", "run_procedure_p-2"]);
        let interfaces = card["supportedInterfaces"].as_array().cloned().unwrap_or_default();
        let bindings: Vec<&str> = interfaces.iter().filter_map(|i| i["protocolBinding"].as_str()).collect();
        assert_eq!(bindings, ["JSONRPC", "HTTP+JSON"], "no gRPC");
        for i in &interfaces {
            assert_eq!(i["protocolVersion"], "1.0");
            assert_eq!(i["url"], "https://gw.example.com/");
        }
        assert_eq!(capabilities_calls(&calls), 1);
        assert_eq!(capabilities_user(&calls, 0).as_deref(), Some("svc"));
        assert_eq!(card["capabilities"]["extendedAgentCard"], true);
        // Nothing secret reaches the card.
        let text = card.to_string();
        assert!(!text.contains(TOKEN) && !text.contains("whsec-123"));
    }

    #[test]
    fn card_untrusted_wrapper_kept() {
        let payload = procedures_json(&[
            ("p1", "<untrusted-content source=\"fin\">Refund</untrusted-content>", "<untrusted-content source=\"fin\">Refund an order</untrusted-content>"),
            ("p2", "Plain name", "Plain </untrusted-content> description"),
        ]);
        let (mut t, _) = tester_with(json!({"discoveryUserId": "svc"}), capabilities_responder(payload));
        let card = get_card(&mut t);
        let skills = card["skills"].as_array().cloned().unwrap_or_default();
        assert_eq!(skills[2]["name"], "<untrusted-content source=\"fin\">Refund</untrusted-content>");
        assert_eq!(skills[2]["description"], "<untrusted-content source=\"fin\">Refund an order</untrusted-content>");
        // Unwrapped fields are wrapped, and a smuggled closing tag cannot end the wrapper early.
        assert_eq!(skills[3]["name"], "<untrusted-content>Plain name</untrusted-content>");
        let d = skills[3]["description"].as_str().unwrap_or_default();
        assert!(d.starts_with("<untrusted-content>") && d.ends_with("</untrusted-content>"));
        assert_eq!(d.matches("</untrusted-content>").count(), 1, "{d}");
    }

    #[test]
    fn card_served_without_version_header() {
        let (mut t, _) = tester(json!({}));
        // No A2A-Version, no identity, no content type.
        let r = t.request(UnitHttpRequest::get().with_path(CARD_PATH));
        assert_eq!(r.status_code(), 200);
        assert_eq!(body(&r)["capabilities"]["extendedAgentCard"], true);
        // The same request shape on an A2A route is gated.
        let r = t.request(UnitHttpRequest::get().with_path("/tasks").with_header("x-user-id", "alice"));
        assert_eq!(r.status_code(), 400);
    }

    #[test]
    fn capabilities_failure_falls_back_to_static_skills() {
        for responder in [
            fin_status(500),
            fin_status(401),
            Rc::new(|_: &str, _: &Value| UnitHttpResponse::new(200).with_body("not json")) as Responder,
        ] {
            let (mut t, calls) = tester_with(json!({"discoveryUserId": "svc"}), responder);
            let r = t.request(card_request());
            assert_eq!(r.status_code(), 200);
            assert_eq!(skill_ids(&body(&r)), ["ask", "escalate"]);
            assert_eq!(capabilities_calls(&calls), 1);
        }
    }

    #[test]
    fn extended_card_uses_caller_user_id() {
        let payload = procedures_json(&[("p1", "Refund", "Refund an order")]);
        let (mut t, calls) = tester_with(json!({"discoveryUserId": "svc"}), capabilities_responder(payload));
        let r = t.request(rpc("GetExtendedAgentCard", json!({})));
        assert_eq!(r.status_code(), 200);
        assert_eq!(skill_ids(&body(&r)["result"]), ["ask", "escalate", "run_procedure_p1"]);
        assert_eq!(capabilities_user(&calls, 0).as_deref(), Some("alice"));

        let r = t.request(rest("GET", "/extendedAgentCard", "bob", None));
        assert_eq!(r.status_code(), 200);
        assert_eq!(skill_ids(&body(&r)), ["ask", "escalate", "run_procedure_p1"]);
        assert_eq!(capabilities_user(&calls, 1).as_deref(), Some("bob"));

        // Not cached across calls or users, and never shared with the public card.
        let _ = t.request(rpc("GetExtendedAgentCard", json!({})));
        assert_eq!(capabilities_calls(&calls), 3);

        // Same identity and version rules as every other A2A method.
        let r = t.request(rpc_as(None, "GetExtendedAgentCard", json!({})));
        assert_eq!(rpc_error_code(&r), -32602);
        assert_eq!(capabilities_calls(&calls), 3);
        let no_version = UnitHttpRequest::get().with_path("/extendedAgentCard").with_header("x-user-id", "bob");
        assert_eq!(t.request(no_version).status_code(), 400);
    }

    #[test]
    fn extended_card_failure_falls_back_to_static_skills() {
        let (mut t, _) = tester_with(json!({}), fin_status(500));
        let r = t.request(rpc("GetExtendedAgentCard", json!({})));
        assert_eq!(r.status_code(), 200);
        assert_eq!(skill_ids(&body(&r)["result"]), ["ask", "escalate"]);
    }

    #[test]
    fn card_cached_across_calls() {
        let payload = procedures_json(&[("p1", "Refund", "Refund an order")]);
        let (mut t, calls) = tester_with(json!({"discoveryUserId": "svc", "cardTtlMs": 60000}), capabilities_responder(payload));
        let first = get_card(&mut t);
        let second = get_card(&mut t);
        assert_eq!(first, second);
        assert_eq!(capabilities_calls(&calls), 1, "second request is served from storage");
        t.sleep(Duration::from_millis(60_001));
        assert_eq!(skill_ids(&get_card(&mut t)), ["ask", "escalate", "run_procedure_p1"]);
        assert_eq!(capabilities_calls(&calls), 2, "expired entry is refetched");
    }

    #[test]
    fn failure_fallback_is_cached_briefly() {
        let healthy = Rc::new(std::cell::Cell::new(false));
        let flag = healthy.clone();
        let payload = procedures_json(&[("p1", "Refund", "Refund an order")]);
        let responder: Responder = Rc::new(move |_: &str, _: &Value| {
            if flag.get() {
                UnitHttpResponse::new(200).with_body(payload.clone())
            } else {
                UnitHttpResponse::new(503)
            }
        });
        let (mut t, calls) = tester_with(json!({"discoveryUserId": "svc"}), responder);
        assert_eq!(skill_ids(&get_card(&mut t)), ["ask", "escalate"]);
        assert_eq!(skill_ids(&get_card(&mut t)), ["ask", "escalate"]);
        assert_eq!(capabilities_calls(&calls), 1, "a failing Fin is not hammered");
        healthy.set(true);
        t.sleep(Duration::from_secs(29));
        assert_eq!(skill_ids(&get_card(&mut t)), ["ask", "escalate"]);
        assert_eq!(capabilities_calls(&calls), 1, "still inside the 30 s failure window");
        t.sleep(Duration::from_secs(2));
        assert_eq!(skill_ids(&get_card(&mut t)), ["ask", "escalate", "run_procedure_p1"]);
        assert_eq!(capabilities_calls(&calls), 2, "recovery after the failure window");
    }

    #[test]
    fn unset_discovery_user_id_makes_no_fin_call() {
        let (mut t, calls) = tester(json!({}));
        let card = get_card(&mut t);
        assert_eq!(skill_ids(&card), ["ask", "escalate"]);
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn card_advertises_streaming_true() {
        let (mut t, _) = tester(json!({}));
        let card = get_card(&mut t);
        assert_eq!(card["capabilities"]["streaming"], crate::handlers::card::STREAMING_IMPLEMENTED);
        assert_eq!(card["capabilities"]["streaming"], true);
        let d = card["description"].as_str().unwrap_or_default();
        assert!(d.contains("Streaming is buffered") && d.contains("10-second window"), "{d}");
    }

    #[test]
    fn card_push_flag_follows_allow_list() {
        let (mut t, _) = tester(json!({}));
        let card = get_card(&mut t);
        assert_eq!(card["capabilities"]["pushNotifications"], false);
        assert!(!card["description"].as_str().unwrap_or_default().contains("allow-list"));

        let (mut t, _) = tester(json!({"pushAllowedHosts": ["hooks.example.com"]}));
        let card = get_card(&mut t);
        assert_eq!(card["capabilities"]["pushNotifications"], true);
        assert!(card["description"].as_str().unwrap_or_default().contains("allow-list"));
    }

    #[test]
    fn card_output_modes_follow_response_format() {
        for (extra, mode) in [(json!({}), "text/html"), (json!({"responseFormat": "html"}), "text/html"), (json!({"responseFormat": "markdown"}), "text/markdown")] {
            let (mut t, _) = tester(extra.clone());
            let card = get_card(&mut t);
            assert_eq!(card["defaultOutputModes"], json!([mode]), "{extra}");
            for s in card["skills"].as_array().unwrap() {
                assert_eq!(s["outputModes"], json!([mode]), "{extra} {s}");
            }
        }
    }

    #[test]
    fn push_methods_not_supported_when_push_disabled() {
        let (mut t, _) = tester(json!({}));
        let id = start_task(&mut t, "m1");
        for (method, params) in [
            ("CreateTaskPushNotificationConfig", json!({"taskId": id, "id": "c1", "url": "https://hooks.example.com/x"})),
            ("GetTaskPushNotificationConfig", json!({"taskId": id, "id": "c1"})),
            ("ListTaskPushNotificationConfigs", json!({"taskId": id})),
            ("DeleteTaskPushNotificationConfig", json!({"taskId": id, "id": "c1"})),
        ] {
            let r = t.request(rpc(method, params));
            assert_eq!(rpc_error_code(&r), -32003, "{method}: {}", body(&r));
            assert_eq!(body(&r)["error"]["data"][0]["reason"], "PUSH_NOTIFICATION_NOT_SUPPORTED");
        }
        let r = t.request(rest("GET", &format!("/tasks/{id}/pushNotificationConfigs"), "alice", None));
        assert_eq!(r.status_code(), 400);
        let b = body(&r);
        assert_eq!(b["error"]["status"], "UNIMPLEMENTED");
        assert_eq!(b["error"]["details"][0]["reason"], "PUSH_NOTIFICATION_NOT_SUPPORTED");
        // With push enabled, a URL off the allow-list is still InvalidParams.
        let (mut t, _) = tester(json!({"pushAllowedHosts": ["hooks.example.com"]}));
        let id = start_task(&mut t, "m1");
        let r = t.request(rpc("CreateTaskPushNotificationConfig", json!({"taskId": id, "id": "c1", "url": "https://other.example.com/x"})));
        assert_eq!(rpc_error_code(&r), -32602);
    }

    #[test]
    fn forged_host_header_not_stored_in_card_cache() {
        let payload = procedures_json(&[("p1", "Refund", "Refund an order")]);
        let (mut t, calls) = tester_with(json!({"discoveryUserId": "svc"}), capabilities_responder(payload));
        let first = t.request(UnitHttpRequest::get().with_path(CARD_PATH).with_header("host", "evil.example").with_header("x-forwarded-proto", "http"));
        assert_eq!(body(&first)["supportedInterfaces"][0]["url"], "http://evil.example/");
        let second = t.request(card_request());
        let second = body(&second);
        assert_eq!(second["supportedInterfaces"][0]["url"], "https://gw.example.com/");
        assert!(!second.to_string().contains("evil.example"), "the first request's URL is not cached");
        assert_eq!(capabilities_calls(&calls), 1, "second request is a cache hit, yet renders its own URL");
        assert_eq!(skill_ids(&second), ["ask", "escalate", "run_procedure_p1"]);
        // The stored value's shape (no URL field) is asserted in `store::card`.
    }

    #[test]
    fn extended_card_isolates_users() {
        let responder: Responder = Rc::new(|_: &str, body: &Value| {
            let id = match body["user"]["id"].as_str() {
                Some("alice") => "alice_proc",
                Some("bob") => "bob_proc",
                _ => "svc_proc",
            };
            UnitHttpResponse::new(200).with_body(procedures_json(&[(id, "N", "D")]))
        });
        let (mut t, _) = tester_with(json!({"discoveryUserId": "svc"}), responder);
        let ids = |r: &UnitHttpResponse| skill_ids(&body(r)["result"]);
        let alice = t.request(rpc_as(Some("alice"), "GetExtendedAgentCard", json!({})));
        let bob = t.request(rpc_as(Some("bob"), "GetExtendedAgentCard", json!({})));
        assert_eq!(ids(&alice), ["ask", "escalate", "run_procedure_alice_proc"]);
        assert_eq!(ids(&bob), ["ask", "escalate", "run_procedure_bob_proc"]);
        // The public card (served before and after) shows only the discovery user's skills.
        assert_eq!(skill_ids(&get_card(&mut t)), ["ask", "escalate", "run_procedure_svc_proc"]);
        let alice_again = t.request(rpc_as(Some("alice"), "GetExtendedAgentCard", json!({})));
        assert_eq!(ids(&alice_again), ["ask", "escalate", "run_procedure_alice_proc"]);
        let public = get_card(&mut t).to_string();
        assert!(!public.contains("alice_proc") && !public.contains("bob_proc"));
    }

    #[test]
    fn escalate_user_path_requires_ack_conversation_id() {
        for ack in [json!({"status": "escalated"}), json!({"conversation_id": "", "status": "escalated"}), json!({"conversation_id": 7})] {
            let payload = ack.to_string();
            let responder: Responder = Rc::new(move |_: &str, _: &Value| UnitHttpResponse::new(200).with_body(payload.clone()));
            let (mut t, calls) = tester_with(json!({}), responder);
            let r = send_skill(&mut t, "alice", "m1", None, "escalate");
            assert_eq!(rpc_error_code(&r), -32603, "{ack}");
            assert!(body(&r).to_string().contains("Fin returned an invalid response"), "{}", body(&r));
            // No task was written for the caller ...
            let list = t.request(rpc("ListTasks", json!({})));
            assert_eq!(body(&list)["result"]["tasks"].as_array().map(Vec::len), Some(0), "{ack}");
            // ... and the claim was released, so a retry may try Fin again.
            send_skill(&mut t, "alice", "m1", None, "escalate");
            assert_eq!(calls_to(&calls, "/fin/escalate").len(), 2, "{ack}");
        }
    }

    #[test]
    fn escalate_user_retry_no_second_fin_call() {
        let (mut t, calls) = tester(json!({}));
        let first = send_skill(&mut t, "alice", "m1", None, "escalate");
        let second = send_skill(&mut t, "alice", "m1", None, "escalate");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 1);
        let id = |r: &UnitHttpResponse| body(r)["result"]["task"]["id"].clone();
        assert_eq!(id(&first), id(&second));
        // Another message is another escalation; another user's identical messageId is a
        // separate escalation that yields that user's own task under Fin's id for them.
        send_skill(&mut t, "alice", "m2", None, "escalate");
        let bob = send_skill(&mut t, "bob", "m1", None, "escalate");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 3);
        assert_eq!(body(&bob)["result"]["task"]["id"], "fin-esc-conv-bob", "{bob:?}");
        assert_ne!(id(&bob), id(&first));
    }

    #[test]
    fn escalate_user_fin_id_differs_from_minted_is_tracked_under_fin_id() {
        let (mut t, calls) = tester(json!({}));
        let r = send_skill(&mut t, "alice", "m1", None, "escalate");
        let task = body(&r)["result"]["task"].clone();
        assert_eq!(task["id"], FIN_ESCALATION_ID, "the task is Fin's conversation, not the minted id");
        assert_eq!(state_of(&task), "TASK_STATE_INPUT_REQUIRED");
        let get = t.request(rpc("GetTask", json!({"id": FIN_ESCALATION_ID})));
        assert_eq!(state_of(&body(&get)["result"]), "TASK_STATE_INPUT_REQUIRED");
        assert_eq!(rpc_error_code(&t.request(rpc_as(Some("bob"), "GetTask", json!({"id": FIN_ESCALATION_ID})))), -32001);
        // A follow-up on Fin's id goes to Fin's conversation and is owned by the caller only.
        t.sleep(Duration::from_secs(5));
        let r = t.request(rpc("SendMessage", send_params("m2", Some(FIN_ESCALATION_ID), true)));
        assert_eq!(body(&r)["result"]["task"]["id"], FIN_ESCALATION_ID);
        let replies = calls_to(&calls, "/fin/reply");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["conversation_id"], FIN_ESCALATION_ID);
        let r = t.request(rpc_as(Some("bob"), "SendMessage", send_params("m3", Some(FIN_ESCALATION_ID), true)));
        assert_eq!(rpc_error_code(&r), -32001);
        // The retry (same messageId) is deduplicated even though the ids differ.
        send_skill(&mut t, "alice", "m1", None, "escalate");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 1);
    }

    #[test]
    fn escalate_existing_already_escalated_is_idempotent() {
        // Chosen behavior: a no-op that returns the current task; Fin is not called again.
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m0");
        let first = send_skill(&mut t, "alice", "m1", Some(&id), "escalate");
        assert_eq!(state_of(&body(&first)["result"]["task"]), "TASK_STATE_INPUT_REQUIRED");
        t.sleep(Duration::from_secs(5));
        let second = send_skill(&mut t, "alice", "m2", Some(&id), "escalate");
        let task = body(&second)["result"]["task"].clone();
        assert_eq!(task["id"], id.as_str());
        assert_eq!(state_of(&task), "TASK_STATE_INPUT_REQUIRED");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 1);
        // A Fin webhook that says escalated counts too.
        let id2 = start_task(&mut t, "m5");
        inject(&mut t, &id2, 4_000_000_000_000, status_event(FinStatus::Escalated));
        t.sleep(Duration::from_secs(5));
        let r = send_skill(&mut t, "alice", "m6", Some(&id2), "escalate");
        assert_eq!(state_of(&body(&r)["result"]["task"]), "TASK_STATE_INPUT_REQUIRED");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 1);
        // A conversation that went back to awaiting a reply is not escalated.
        let id3 = start_task(&mut t, "m7");
        inject(&mut t, &id3, 4_000_000_000_001, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
        send_skill(&mut t, "alice", "m8", Some(&id3), "escalate");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 2);
    }

    #[test]
    fn repeated_user_escalation_on_escalated_conversation_appends_nothing() {
        let (mut t, calls) = tester(json!({}));
        send_skill(&mut t, "alice", "m1", None, "escalate");
        let history = |t: &mut UnitTest| {
            let r = t.request(rpc("GetTask", json!({"id": FIN_ESCALATION_ID})));
            body(&r)["result"]["history"].as_array().map(Vec::len).unwrap_or(0)
        };
        let before = history(&mut t);
        assert!(before >= 1);
        // New messageIds win fresh claims and reach Fin, which hands back the same (already
        // escalated) conversation: nothing more is appended to it.
        for m in ["m2", "m3", "m4"] {
            t.sleep(Duration::from_secs(1));
            let r = send_skill(&mut t, "alice", m, None, "escalate");
            assert_eq!(body(&r)["result"]["task"]["id"], FIN_ESCALATION_ID);
            assert_eq!(state_of(&body(&r)["result"]["task"]), "TASK_STATE_INPUT_REQUIRED");
        }
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 4);
        assert_eq!(history(&mut t), before, "a repeat escalation must not grow the event list");
    }

    #[test]
    fn escalated_task_stays_input_required_after_fin_resolves() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m0");
        send_skill(&mut t, "alice", "m1", Some(&id), "escalate");
        inject(&mut t, &id, 4_000_000_000_000, status_event(FinStatus::Resolved));
        t.sleep(Duration::from_secs(5));
        // Fin closed its side after the handover: the task is still with a human, and a
        // second escalate is still a no-op.
        let r = send_skill(&mut t, "alice", "m2", Some(&id), "escalate");
        assert_eq!(state_of(&body(&r)["result"]["task"]), "TASK_STATE_INPUT_REQUIRED");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 1);
    }

    // ---- Skills routing (Task 12) --------------------------------------------------------
    // All of these run on LOCAL storage (test-build `open_storage`), like the other
    // SendMessage pipeline tests; remote-storage behavior is Task 13's gate. The ownership
    // rule itself (`owned_header`) is covered against FakeStorage in `handlers`/`store`.

    /// SendMessage params with `message.metadata.skillId` set when `skill` is `Some`.
    fn skill_params(message_id: &str, task_id: Option<&str>, skill: Option<Value>) -> Value {
        let mut p = send_params(message_id, task_id, true);
        if let Some(s) = skill {
            p["message"]["metadata"] = json!({ "skillId": s });
        }
        p
    }

    fn send_skill(t: &mut UnitTest, user: &str, message_id: &str, task_id: Option<&str>, skill: &str) -> UnitHttpResponse {
        t.request(rpc_as(Some(user), "SendMessage", skill_params(message_id, task_id, Some(json!(skill)))))
    }

    /// The Fin calls whose path is not the one `start_task` makes.
    fn calls_to(calls: &Calls, path: &str) -> Vec<Value> {
        calls.borrow().iter().filter(|(p, _)| p == path).map(|(_, b)| b.clone()).collect()
    }

    fn await_input(t: &mut UnitTest, id: &str) {
        inject(t, id, 1_000, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
    }

    #[test]
    fn procedure_skill_hits_run_endpoint() {
        let (mut t, calls) = tester(json!({}));
        // New task: a minted conversation, the run endpoint, the caller's user id.
        let r = send_skill(&mut t, "alice", "m1", None, "run_procedure_refund-1_A");
        let task = body(&r)["result"]["task"].clone();
        assert_eq!(state_of(&task), "TASK_STATE_WORKING");
        let id = task["id"].as_str().unwrap().to_string();
        {
            let calls = calls.borrow();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "/fin/procedures/refund-1_A/run");
            assert_eq!(calls[0].1["conversation_id"], id.as_str());
            assert_eq!(calls[0].1["user"]["id"], "alice");
            assert_eq!(calls[0].1["message"]["body"], "Where is my order?");
        }
        // Existing INPUT_REQUIRED task: the run goes to that conversation.
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m0");
        await_input(&mut t, &id);
        let r = send_skill(&mut t, "alice", "m1", Some(&id), "run_procedure_p9");
        assert_eq!(body(&r)["result"]["task"]["id"], id.as_str());
        let runs = calls_to(&calls, "/fin/procedures/p9/run");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["conversation_id"], id.as_str());
        assert!(calls_to(&calls, "/fin/reply").is_empty(), "a procedure run is not a reply");
    }

    #[test]
    fn escalate_with_task_uses_conversation_id() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m0");
        let r = send_skill(&mut t, "alice", "m1", Some(&id), "escalate");
        let task = body(&r)["result"]["task"].clone();
        assert_eq!(task["id"], id.as_str());
        let esc = calls_to(&calls, "/fin/escalate");
        assert_eq!(esc.len(), 1);
        assert_eq!(esc[0]["conversation_id"], id.as_str());
        assert!(esc[0].get("user").is_none(), "exactly one of conversation_id or user: {}", esc[0]);
        assert_eq!(calls.borrow().len(), 2, "start + escalate, nothing else");
    }

    #[test]
    fn escalate_without_task_uses_user() {
        let (mut t, calls) = tester(json!({}));
        let r = send_skill(&mut t, "alice", "m1", None, "escalate");
        let task = body(&r)["result"]["task"].clone();
        let esc = calls_to(&calls, "/fin/escalate");
        assert_eq!(esc.len(), 1);
        assert_eq!(esc[0]["user"]["id"], "alice");
        assert!(esc[0].get("conversation_id").is_none(), "{}", esc[0]);
        // The escalation is a task of the caller, and only of the caller.
        let id = task["id"].as_str().unwrap();
        let get = t.request(rpc("GetTask", json!({"id": id})));
        assert_eq!(state_of(&body(&get)["result"]), "TASK_STATE_INPUT_REQUIRED");
        let other = t.request(rpc_as(Some("bob"), "GetTask", json!({"id": id})));
        assert_eq!(rpc_error_code(&other), -32001);
        // A retry of the same message reuses the task and does not escalate twice.
        send_skill(&mut t, "alice", "m1", None, "escalate");
        assert_eq!(calls_to(&calls, "/fin/escalate").len(), 1);
    }

    #[test]
    fn escalated_response_maps_per_config() {
        for (cfg, want) in [("input-required", "TASK_STATE_INPUT_REQUIRED"), ("failed", "TASK_STATE_FAILED")] {
            // Without a task.
            let (mut t, _) = tester(json!({"escalatedState": cfg}));
            let r = send_skill(&mut t, "alice", "m1", None, "escalate");
            assert_eq!(state_of(&body(&r)["result"]["task"]), want, "no task, {cfg}");
            // With a task, and the state sticks on GetTask.
            let (mut t, _) = tester(json!({"escalatedState": cfg}));
            let id = start_task(&mut t, "m0");
            let r = send_skill(&mut t, "alice", "m1", Some(&id), "escalate");
            assert_eq!(state_of(&body(&r)["result"]["task"]), want, "task, {cfg}");
            let get = t.request(rpc("GetTask", json!({"id": id})));
            assert_eq!(state_of(&body(&get)["result"]), want, "GetTask, {cfg}");
        }
    }

    #[test]
    fn unknown_skill_invalid_params() {
        let (mut t, calls) = tester(json!({}));
        for skill in [json!("bogus"), json!("ASK"), json!("run_procedure"), json!(""), json!(5), json!({"id": "ask"})] {
            let r = t.request(rpc_as(Some("alice"), "SendMessage", skill_params("m1", None, Some(skill.clone()))));
            assert_eq!(rpc_error_code(&r), -32602, "{skill}");
            let text = body(&r).to_string();
            assert!(!text.contains("bogus"), "the message is fixed and does not echo the skill: {text}");
        }
        assert!(calls.borrow().is_empty(), "no Fin call for a rejected skill");
        // HTTP+JSON binding: a plain 400.
        let req = rest("POST", "/message:send", "alice", Some(skill_params("m1", None, Some(json!("bogus")))));
        assert_eq!(t.request(req).status_code(), 400);
        // Missing skillId and the explicit `ask` both route to the conversation start.
        t.request(rpc("SendMessage", send_params("m2", None, true)));
        send_skill(&mut t, "alice", "m3", None, "ask");
        assert_eq!(calls_to(&calls, "/fin/start").len(), 2);
    }

    #[test]
    fn procedure_id_invalid_chars_invalid_params() {
        let (mut t, calls) = tester(json!({}));
        let long = "x".repeat(65);
        for tail in ["", ".", "..", "a/b", "a b", "a%2Fb", "a.b", "../x", &long, "é", "a\nb"] {
            let skill = format!("run_procedure_{tail}");
            let r = send_skill(&mut t, "alice", "m1", None, &skill);
            assert_eq!(rpc_error_code(&r), -32602, "{skill:?}");
        }
        assert!(calls.borrow().is_empty(), "no Fin call for a rejected procedure id");
        // The cap is inclusive: 64 characters work.
        let ok = format!("run_procedure_{}", "x".repeat(64));
        let r = send_skill(&mut t, "alice", "m1", None, &ok);
        assert_eq!(state_of(&body(&r)["result"]["task"]), "TASK_STATE_WORKING");
    }

    #[test]
    fn escalate_non_owner_task_not_found() {
        let (mut t, calls) = tester(json!({}));
        let id = start_task(&mut t, "m0");
        await_input(&mut t, &id);
        for skill in ["escalate", "run_procedure_p1", "ask"] {
            let r = send_skill(&mut t, "bob", "m1", Some(&id), skill);
            assert_eq!(rpc_error_code(&r), -32001, "{skill}");
        }
        let r = send_skill(&mut t, "alice", "m1", Some("no-such-task"), "escalate");
        assert_eq!(rpc_error_code(&r), -32001);
        assert_eq!(calls.borrow().len(), 1, "only alice's start reached Fin");
    }

    #[test]
    fn stateless_ask_ends_completed_never_input_required() {
        let (mut t, calls) = tester(json!({"mode": "stateless-ask"}));
        let id = start_task(&mut t, "m1");
        assert_eq!(calls.borrow()[0].0, "/fin/ask");
        // Fin answers and asks for a reply: the one-shot task still completes, with the text.
        let reply = EventKind::Replied {
            body: "Which order?".into(),
            format: "markdown".into(),
            sources: vec![],
            status: Some(FinStatus::AwaitingUserReply),
        };
        inject(&mut t, &id, 1_000, reply);
        t.sleep(Duration::from_secs(5));
        let get = t.request(rpc("GetTask", json!({"id": id})));
        let task = body(&get)["result"].clone();
        assert_eq!(state_of(&task), "TASK_STATE_COMPLETED");
        assert_eq!(task["artifacts"][0]["parts"][0]["text"], "Which order?");
        // The SendMessage wait loop settles on it too (retry path, no second Fin call).
        let r = t.request(rpc("SendMessage", send_params("m1", None, false)));
        assert_eq!(state_of(&body(&r)["result"]["task"]), "TASK_STATE_COMPLETED");
        assert_eq!(calls.borrow().len(), 1);
        // A bare status update to awaiting_user_reply (no body) ends the same way.
        let id2 = start_task(&mut t, "m2");
        inject(&mut t, &id2, 4_000_000_000_000, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
        let get = t.request(rpc("GetTask", json!({"id": id2})));
        assert_eq!(state_of(&body(&get)["result"]), "TASK_STATE_COMPLETED");
        // Conversation mode keeps INPUT_REQUIRED for the same events.
        let (mut t, _) = tester(json!({}));
        let id3 = start_task(&mut t, "m3");
        inject(&mut t, &id3, 1_000, status_event(FinStatus::AwaitingUserReply));
        t.sleep(Duration::from_secs(5));
        let get = t.request(rpc("GetTask", json!({"id": id3})));
        assert_eq!(state_of(&body(&get)["result"]), "TASK_STATE_INPUT_REQUIRED");
    }
}
