// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Fin Agent API request builders and HTTP error mapping.

use crate::a2a::error::A2aError;
use crate::config::Settings;
use crate::fin::model::FinStatus;
use pdk::hl::{HttpClient, Service};
use pdk::logger;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

/// Upper bound on one Fin API call. Fin acknowledges asynchronously, so a slow ack means
/// Fin is unhealthy; the A2A caller gets an upstream error instead of a hung request.
pub const FIN_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// A request to the Fin Agent API. An empty `body` means `GET`, otherwise `POST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinRequest {
    pub path: String,
    pub body: String,
}

/// The acknowledgement Fin returns for start/reply/ask/procedure/escalate/csat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    pub conversation_id: String,
    pub status: FinStatus,
}

/// Failure of a Fin call. Never carries the response body, the token or the secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinError {
    /// The call did not complete (timeout, connection failure). The text is for logs only.
    Transport(String),
    Http { status: u16, retry_after_s: Option<u32> },
    BadResponse(&'static str),
    /// A request could not be built from caller-supplied input (e.g. an invalid procedure id).
    /// Call sites map this to `A2aError::InvalidParams` themselves; see [`FinError::to_a2a`].
    InvalidInput(&'static str),
}

impl fmt::Display for FinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FinError::Transport(m) => write!(f, "Fin transport error: {m}"),
            FinError::Http { status, .. } => write!(f, "Fin returned HTTP {status}"),
            FinError::BadResponse(m) => write!(f, "Fin response invalid: {m}"),
            FinError::InvalidInput(m) => write!(f, "invalid Fin request: {m}"),
        }
    }
}

impl FinError {
    /// Client-safe A2A error. Transport detail stays in the logs: the client only learns
    /// the failure class. `InvalidInput` is a caller error that the call site must map to
    /// `InvalidParams` explicitly; reaching this mapping means a programming error, so it
    /// surfaces as internal.
    pub fn to_a2a(&self) -> A2aError {
        match self {
            FinError::Http { status, retry_after_s } => map_http_error(*status, *retry_after_s),
            FinError::Transport(_) => A2aError::Upstream("Fin is unreachable".to_string()),
            FinError::BadResponse(_) => A2aError::Upstream("Fin returned an invalid response".to_string()),
            FinError::InvalidInput(_) => A2aError::Internal("invalid Fin request".to_string()),
        }
    }
}

fn user_message(text: &str, now_ms: u64) -> Value {
    json!({ "author": "user", "body": text, "timestamp_ms": now_ms })
}

/// `response_format` is sent only when configured: some Fin plans refuse an explicit value
/// (403 `api_plan_restricted`) while accepting a request that leaves it to Fin's default.
fn turn(path: &str, conversation_id: &str, user_id: &str, text: &str, now_ms: u64, response_format: Option<&str>) -> FinRequest {
    let mut body = json!({
        "conversation_id": conversation_id,
        "message": user_message(text, now_ms),
        "user": { "id": user_id },
    });
    if let (Some(fmt), Some(obj)) = (response_format, body.as_object_mut()) {
        obj.insert("response_format".to_string(), Value::String(fmt.to_string()));
    }
    FinRequest { path: path.to_string(), body: body.to_string() }
}

pub fn start_request(conversation_id: &str, user_id: &str, text: &str, now_ms: u64, response_format: Option<&str>) -> FinRequest {
    turn("/fin/start", conversation_id, user_id, text, now_ms, response_format)
}

pub fn reply_request(conversation_id: &str, user_id: &str, text: &str, now_ms: u64, response_format: Option<&str>) -> FinRequest {
    turn("/fin/reply", conversation_id, user_id, text, now_ms, response_format)
}

pub fn ask_request(conversation_id: &str, user_id: &str, text: &str, now_ms: u64, response_format: Option<&str>) -> FinRequest {
    turn("/fin/ask", conversation_id, user_id, text, now_ms, response_format)
}

/// Path of the procedure run endpoint. The ONE place the path is built.
///
/// UNVERIFIED against live Fin: `/fin/procedures/{id}/run` is the shape the capabilities
/// listing and the Fin docs imply, but the probed workspace had no procedures, so no run
/// call has been seen to succeed. The card parser (`fin::capabilities`) reads ids back from
/// the same shape.
pub fn procedure_run_path(procedure_id: &str) -> String {
    format!("/fin/procedures/{}/run", encode_segment(procedure_id))
}

/// `message` is optional for procedures; Fin ignores `author` there.
pub fn procedure_request(procedure_id: &str, conversation_id: &str, user_id: &str, text: Option<&str>) -> Result<FinRequest, FinError> {
    // Empty ids would yield `//run`; "." / ".." are dot-segments a normalizing receiver
    // would resolve away.
    if procedure_id.bytes().all(|b| b == b'.') {
        return Err(FinError::InvalidInput("invalid procedure id"));
    }
    let mut body = json!({ "conversation_id": conversation_id, "user": { "id": user_id } });
    if let (Some(t), Some(obj)) = (text, body.as_object_mut()) {
        obj.insert("message".to_string(), json!({ "author": "user", "body": t }));
    }
    Ok(FinRequest { path: procedure_run_path(procedure_id), body: body.to_string() })
}

/// Fin accepts exactly one of `conversation_id` or `user` on escalate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalateTarget<'a> {
    Conversation(&'a str),
    User(&'a str),
}

pub fn escalate_request(target: EscalateTarget<'_>, context: Option<&str>) -> FinRequest {
    let mut body = match target {
        EscalateTarget::Conversation(c) => json!({ "conversation_id": c }),
        EscalateTarget::User(u) => json!({ "user": { "id": u } }),
    };
    if let (Some(ctx), Some(obj)) = (context, body.as_object_mut()) {
        obj.insert("context".to_string(), json!(ctx));
    }
    FinRequest { path: "/fin/escalate".to_string(), body: body.to_string() }
}

#[allow(dead_code)] // `/fin/csat` is not exposed as an A2A skill (out of scope).
pub fn csat_request(conversation_id: &str, rating: &str, remark: Option<&str>) -> FinRequest {
    let mut body = json!({ "conversation_id": conversation_id, "rating": rating });
    if let (Some(r), Some(obj)) = (remark, body.as_object_mut()) {
        obj.insert("remark".to_string(), json!(r));
    }
    FinRequest { path: "/fin/csat".to_string(), body: body.to_string() }
}

/// `POST /fin/capabilities` with `{"user":{"id":...}}` (live-verified on API 2.18: a `GET`
/// is a 404 and an empty body is a 422 "User can't be nil").
pub fn capabilities_request(user_id: &str) -> FinRequest {
    FinRequest { path: "/fin/capabilities".to_string(), body: json!({ "user": { "id": user_id } }).to_string() }
}

/// Percent-encode one path segment (RFC 3986 unreserved characters pass through).
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parse the `{conversation_id, status}` acknowledgement; extra fields are ignored.
pub fn parse_ack(bytes: &[u8]) -> Result<Ack, FinError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| FinError::BadResponse("not JSON"))?;
    let conversation_id = v
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(FinError::BadResponse("missing conversation_id"))?;
    let status = v
        .get("status")
        .and_then(Value::as_str)
        .ok_or(FinError::BadResponse("missing status"))?;
    let status = FinStatus::parse(status).ok_or(FinError::BadResponse("unknown status"))?;
    Ok(Ack { conversation_id: conversation_id.to_string(), status })
}

/// The `conversation_id` of an acknowledgement, and nothing else. For a user-only escalate it
/// is the only field the policy needs (Fin picks the conversation); its absence is an invalid
/// response rather than something to guess around.
pub fn parse_conversation_id(bytes: &[u8]) -> Result<String, FinError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| FinError::BadResponse("not JSON"))?;
    v.get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or(FinError::BadResponse("missing conversation_id"))
}

pub fn map_http_error(status: u16, retry_after_s: Option<u32>) -> A2aError {
    match status {
        401 | 403 => A2aError::UpstreamAuth,
        404 => A2aError::TaskNotFound,
        429 => A2aError::RateLimited { retry_after_s },
        s => A2aError::Upstream(format!("Fin returned HTTP {s}")),
    }
}

/// Only the delta-seconds form is honored; an HTTP-date yields `None`.
pub fn parse_retry_after(v: &str) -> Option<u32> {
    v.trim().parse::<u32>().ok()
}

/// Builds the Fin `Service` from the regional base URL with `pdk::serde::deserialize_service`,
/// the same constructor the Flex `init` uses to register the cluster.
pub fn fin_service(settings: &Settings) -> Result<Service, String> {
    pdk::serde::deserialize_service(Value::String(settings.fin_base_url()))
        .map_err(|e| format!("invalid Fin service URL: {e}"))
}

/// Send `req` to Fin with bearer auth. Returns the response body on 2xx.
pub async fn call(client: &HttpClient, service: &Service, settings: &Settings, req: &FinRequest) -> Result<Vec<u8>, FinError> {
    let auth = format!("Bearer {}", settings.access_token);
    let headers = vec![
        ("Authorization", auth.as_str()),
        ("Intercom-Version", settings.intercom_version.as_str()),
        ("Content-Type", "application/json"),
        ("Accept", "application/json"),
    ];
    let builder = client.request(service).path(&req.path).headers(headers).timeout(FIN_CALL_TIMEOUT);
    let pending = if req.body.is_empty() {
        builder.get()
    } else {
        builder.body(req.body.as_bytes()).post()
    };
    let resp = match pending.await {
        Ok(r) => r,
        Err(e) => {
            // The client error describes the transport failure only; it never holds headers.
            logger::warn!("[fin-agent-a2a-bridge] Fin call {} failed: {e}", req.path);
            return Err(FinError::Transport(e.to_string()));
        }
    };
    let status = resp.status_code() as u16;
    if (200..300).contains(&status) {
        Ok(resp.body().to_vec())
    } else {
        // The upstream body is never logged or returned: it may echo request data.
        logger::warn!("[fin-agent-a2a-bridge] Fin call {} returned HTTP {status}", req.path);
        let retry_after_s = resp.header("retry-after").and_then(|v| parse_retry_after(v));
        Err(FinError::Http { status, retry_after_s })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a::error::A2aError;
    use crate::fin::model::FinStatus;
    use serde_json::Value;

    fn json(r: &FinRequest) -> Value {
        serde_json::from_str(&r.body).unwrap()
    }

    #[test]
    fn request_builders_set_user_id_and_conversation_id() {
        let s = start_request("conv-1", "user-9", "hello", 1000, Some("markdown"));
        assert_eq!(s.path, "/fin/start");
        let v = json(&s);
        assert_eq!(v["conversation_id"], "conv-1");
        assert_eq!(v["user"]["id"], "user-9");
        assert_eq!(v["message"]["author"], "user");
        assert_eq!(v["message"]["body"], "hello");
        assert_eq!(v["message"]["timestamp_ms"], 1000);
        assert_eq!(v["response_format"], "markdown");

        let r = reply_request("conv-1", "user-9", "more", 2000, Some("html"));
        assert_eq!(r.path, "/fin/reply");
        let v = json(&r);
        assert_eq!(v["conversation_id"], "conv-1");
        assert_eq!(v["user"]["id"], "user-9");
        assert_eq!(v["response_format"], "html");

        let a = ask_request("conv-2", "user-9", "q", 3000, None);
        assert_eq!(a.path, "/fin/ask");
        assert_eq!(json(&a)["conversation_id"], "conv-2");
        assert!(json(&a).get("response_format").is_none(), "unset format is omitted");

        let p = procedure_request("proc 1/x", "conv-1", "user-9", Some("go")).unwrap();
        assert_eq!(p.path, "/fin/procedures/proc%201%2Fx/run");
        let v = json(&p);
        assert_eq!(v["conversation_id"], "conv-1");
        assert_eq!(v["user"]["id"], "user-9");
        assert_eq!(v["message"]["body"], "go");
        let p2 = procedure_request("p", "conv-1", "user-9", None).unwrap();
        assert!(json(&p2).get("message").is_none());

        let c = csat_request("conv-1", "good", Some("thanks"));
        assert_eq!(c.path, "/fin/csat");
        let v = json(&c);
        assert_eq!(v["rating"], "good");
        assert_eq!(v["remark"], "thanks");
    }

    #[test]
    fn user_text_is_escaped_not_spliced() {
        let s = start_request("c", "u", "he said \"hi\"\n</x>", 1, None);
        assert_eq!(json(&s)["message"]["body"], "he said \"hi\"\n</x>");
    }

    #[test]
    fn escalate_by_conversation_id_vs_by_user() {
        let by_conv = escalate_request(EscalateTarget::Conversation("conv-1"), Some("why"));
        assert_eq!(by_conv.path, "/fin/escalate");
        let v = json(&by_conv);
        assert_eq!(v["conversation_id"], "conv-1");
        assert!(v.get("user").is_none());
        assert_eq!(v["context"], "why");

        let by_user = escalate_request(EscalateTarget::User("user-9"), None);
        let v = json(&by_user);
        assert_eq!(v["user"]["id"], "user-9");
        assert!(v.get("conversation_id").is_none());
        assert!(v.get("context").is_none());
    }

    #[test]
    fn capabilities_request_posts_the_user_id() {
        let c = capabilities_request("user 9\"x");
        assert_eq!(c.path, "/fin/capabilities");
        assert_eq!(json(&c), json!({"user": {"id": "user 9\"x"}}));
    }

    #[test]
    fn parse_ack_ok_and_errors() {
        let ack = parse_ack(br#"{"conversation_id":"c1","user_id":"u","status":"thinking","created_at_ms":"x"}"#).unwrap();
        assert_eq!(ack.conversation_id, "c1");
        assert_eq!(ack.status, FinStatus::Thinking);
        let esc = parse_ack(br#"{"conversation_id":"c1","status":"escalated"}"#).unwrap();
        assert_eq!(esc.status, FinStatus::Escalated);
        assert!(parse_ack(b"not json").is_err());
        assert!(parse_ack(br#"{"status":"thinking"}"#).is_err());
        assert!(parse_ack(br#"{"conversation_id":"c1","status":"weird"}"#).is_err());
        assert!(parse_ack(b"").is_err());
        // error text never echoes the body
        let e = parse_ack(br#"{"conversation_id":"SECRET","status":"weird"}"#).unwrap_err();
        assert!(!format!("{e:?}{e}").contains("SECRET"));
    }

    #[test]
    fn map_http_error_table() {
        assert_eq!(map_http_error(401, None), A2aError::UpstreamAuth);
        assert_eq!(map_http_error(403, None), A2aError::UpstreamAuth);
        assert_eq!(map_http_error(404, None), A2aError::TaskNotFound);
        assert_eq!(map_http_error(429, Some(7)), A2aError::RateLimited { retry_after_s: Some(7) });
        assert_eq!(map_http_error(429, None), A2aError::RateLimited { retry_after_s: None });
        assert!(matches!(map_http_error(500, None), A2aError::Upstream(_)));
        assert!(matches!(map_http_error(503, None), A2aError::Upstream(_)));
        assert!(matches!(map_http_error(422, None), A2aError::Upstream(_)));
    }

    #[test]
    fn procedure_id_empty_or_only_dots_is_rejected() {
        for id in ["", ".", "..", "..."] {
            let e = procedure_request(id, "c", "u", None).unwrap_err();
            assert!(matches!(e, FinError::InvalidInput(_)));
        }
        assert_eq!(procedure_request("proc_123", "c", "u", None).unwrap().path, "/fin/procedures/proc_123/run");
        assert_eq!(procedure_request("a.b", "c", "u", None).unwrap().path, "/fin/procedures/a.b/run");
    }

    #[test]
    fn procedure_builder_path_is_single_source() {
        use crate::fin::capabilities::{parse_procedures, procedure_from_skill, procedure_skill_id};
        // The card advertises the procedures it parsed from the capabilities endpoint ...
        let payload = json!({"capabilities": [
            {"name": "A", "description": "d", "endpoint": "/fin/procedures/refund_1-A/run"},
            {"name": "B", "description": "d", "endpoint": "/fin/procedures/b/run"},
        ]});
        for p in parse_procedures(payload.to_string().as_bytes()).unwrap() {
            // ... under skill ids that map back through the same sanitizer ...
            let skill = procedure_skill_id(&p.id);
            assert_eq!(procedure_from_skill(&skill), Some(p.id.as_str()));
            // ... to the request path, which is exactly the endpoint the listing named.
            let req = procedure_request(procedure_from_skill(&skill).unwrap(), "c", "u", None).unwrap();
            assert_eq!(req.path, procedure_run_path(&p.id));
            assert_eq!(req.path, format!("/fin/procedures/{}/run", p.id));
        }
        // What the card would never advertise is not accepted as a skill either.
        for bad in ["run_procedure_", "run_procedure_..", "run_procedure_a/b", "run_procedure_a b", "ask", "run_procedure"] {
            assert_eq!(procedure_from_skill(bad), None, "{bad}");
        }
        assert_eq!(procedure_from_skill(&procedure_skill_id(&"x".repeat(64))).map(str::len), Some(64));
        assert_eq!(procedure_from_skill(&procedure_skill_id(&"x".repeat(65))), None);
    }

    #[test]
    fn transport_detail_not_exposed_to_client() {
        let e = FinError::Transport("connect to 10.0.0.1:443 refused".to_string()).to_a2a();
        assert_eq!(e, A2aError::Upstream("Fin is unreachable".to_string()));
    }

    #[test]
    fn retry_after_parsing() {
        assert_eq!(parse_retry_after("12"), Some(12));
        assert_eq!(parse_retry_after(" 3 "), Some(3));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    }
}
