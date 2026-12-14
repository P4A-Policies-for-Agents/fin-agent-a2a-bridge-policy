// Copyright 2026 Salesforce, Inc. All rights reserved.
//! A2A error taxonomy and google.rpc.ErrorInfo / Status rendering.

use super::route::Binding;
use serde_json::{json, Map, Value};

/// `google.rpc.ErrorInfo` domain for the standard A2A / JSON-RPC reasons.
pub const A2A_DOMAIN: &str = "a2a-protocol.org";
/// `google.rpc.ErrorInfo` domain for reasons specific to this bridge (`UPSTREAM_*`,
/// `PAYLOAD_TOO_LARGE`, the -32029 rate limit).
pub const DOMAIN: &str = "fin-agent-a2a-bridge";
const ERROR_INFO_TYPE: &str = "type.googleapis.com/google.rpc.ErrorInfo";

#[derive(Debug, Clone, PartialEq)]
pub enum A2aError {
    VersionNotSupported,
    MethodNotFound,
    InvalidParams(String),
    TaskNotFound,
    TaskNotCancelable,
    /// Push notifications are not enabled on this agent (-32003).
    PushNotificationNotSupported,
    UnsupportedOperation(String),
    UpstreamAuth,
    RateLimited { retry_after_s: Option<u32> },
    Upstream(String),
    /// Fin answered 2xx but broke the bridge's protocol expectations (e.g. acknowledged a
    /// different conversation id than the one the request carried).
    UpstreamProtocol,
    Internal(String),
    /// Body is not valid JSON (-32700).
    ParseError,
    /// Bad JSON-RPC envelope (-32600).
    InvalidRequest(String),
    /// Request body over the A2A size cap; rejected before parsing (-32600, HTTP 413).
    PayloadTooLarge,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    pub status: u32,
    pub content_type: &'static str,
    pub body: String,
}

struct Shape {
    rpc_code: i64,
    http: u32,
    status: &'static str,
    reason: &'static str,
    domain: &'static str,
    message: &'static str,
    detail: Option<String>,
    retry_after_s: Option<u32>,
}

fn shape(e: &A2aError) -> Shape {
    let s = |rpc_code, http, status, reason, message| Shape {
        rpc_code, http, status, reason, domain: A2A_DOMAIN, message, detail: None, retry_after_s: None,
    };
    // Bridge-specific reasons carry the bridge's own domain.
    let b = |rpc_code, http, status, reason, message| Shape { domain: DOMAIN, ..s(rpc_code, http, status, reason, message) };
    match e {
        A2aError::VersionNotSupported => s(-32009, 400, "FAILED_PRECONDITION", "VERSION_NOT_SUPPORTED", "Version not supported: A2A-Version 1.0 is required"),
        A2aError::MethodNotFound => s(-32601, 404, "NOT_FOUND", "METHOD_NOT_FOUND", "Method not found"),
        A2aError::InvalidParams(d) => Shape { detail: Some(d.clone()), ..s(-32602, 400, "INVALID_ARGUMENT", "INVALID_PARAMS", "Invalid parameters") },
        A2aError::TaskNotFound => s(-32001, 404, "NOT_FOUND", "TASK_NOT_FOUND", "Task not found"),
        A2aError::TaskNotCancelable => s(-32002, 409, "FAILED_PRECONDITION", "TASK_NOT_CANCELLABLE", "Task cannot be canceled"),
        A2aError::PushNotificationNotSupported => s(-32003, 400, "UNIMPLEMENTED", "PUSH_NOTIFICATION_NOT_SUPPORTED", "Push notifications are not supported"),
        A2aError::UnsupportedOperation(d) => Shape { detail: Some(d.clone()), ..s(-32004, 400, "UNIMPLEMENTED", "UNSUPPORTED_OPERATION", "Unsupported operation") },
        A2aError::UpstreamAuth => b(-32603, 502, "UNAVAILABLE", "UPSTREAM_AUTH_FAILED", "Upstream authentication failed"),
        A2aError::RateLimited { retry_after_s } => Shape { retry_after_s: *retry_after_s, ..b(-32029, 429, "RESOURCE_EXHAUSTED", "RESOURCE_EXHAUSTED", "Rate limit exceeded") },
        A2aError::Upstream(d) => Shape { detail: Some(d.clone()), ..b(-32603, 502, "UNAVAILABLE", "UPSTREAM_ERROR", "Upstream error") },
        A2aError::UpstreamProtocol => b(-32603, 502, "UNAVAILABLE", "UPSTREAM_PROTOCOL", "Upstream protocol error"),
        A2aError::Internal(d) => Shape { detail: Some(d.clone()), ..s(-32603, 500, "INTERNAL", "INTERNAL", "Internal error") },
        A2aError::ParseError => s(-32700, 400, "INVALID_ARGUMENT", "PARSE_ERROR", "Parse error"),
        A2aError::InvalidRequest(d) => Shape { detail: Some(d.clone()), ..s(-32600, 400, "INVALID_ARGUMENT", "INVALID_REQUEST", "Invalid request") },
        A2aError::PayloadTooLarge => b(-32600, 413, "INVALID_ARGUMENT", "PAYLOAD_TOO_LARGE", "Request body too large"),
    }
}

fn error_info(sh: &Shape) -> Value {
    let mut md = Map::new();
    if let Some(d) = &sh.detail {
        md.insert("detail".into(), Value::String(d.clone()));
    }
    if let Some(r) = sh.retry_after_s {
        md.insert("retryAfterSeconds".into(), Value::String(r.to_string()));
    }
    let mut o = json!({"@type": ERROR_INFO_TYPE, "reason": sh.reason, "domain": sh.domain});
    if !md.is_empty() {
        o["metadata"] = Value::Object(md);
    }
    o
}

/// Render an error for the given binding. JSON-RPC: HTTP 200 in-band with
/// `error.data = [ErrorInfo]`. HTTP+JSON: native status with a `google.rpc.Status` body.
pub fn render(err: &A2aError, binding: Binding, rpc_id: Option<&Value>) -> Rendered {
    let sh = shape(err);
    let info = error_info(&sh);
    let (status, body) = match binding {
        Binding::JsonRpc => (
            200,
            json!({
                "jsonrpc": "2.0",
                "id": rpc_id.cloned().unwrap_or(Value::Null),
                "error": {"code": sh.rpc_code, "message": sh.message, "data": [info]},
            }),
        ),
        Binding::HttpJson => (
            sh.http,
            json!({"error": {
                "code": sh.http,
                "status": sh.status,
                "message": sh.message,
                "details": [info],
            }}),
        ),
    };
    Rendered {
        status,
        content_type: "application/json",
        body: body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a::route::Binding;
    use serde_json::{json, Value};

    fn body(r: &Rendered) -> Value {
        serde_json::from_str(&r.body).unwrap()
    }

    #[test]
    fn version_missing_rejected_jsonrpc_200_minus_32009_with_errorinfo_array() {
        let id = json!(7);
        let r = render(&A2aError::VersionNotSupported, Binding::JsonRpc, Some(&id));
        assert_eq!(r.status, 200);
        assert_eq!(r.content_type, "application/json");
        let b = body(&r);
        assert_eq!(b["jsonrpc"], "2.0");
        assert_eq!(b["id"], 7);
        assert_eq!(b["error"]["code"], -32009);
        let data = b["error"]["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["@type"], "type.googleapis.com/google.rpc.ErrorInfo");
        assert_eq!(data[0]["reason"], "VERSION_NOT_SUPPORTED");
        assert_eq!(data[0]["domain"], "a2a-protocol.org");
    }

    #[test]
    fn version_missing_rest_400_google_rpc_status() {
        let r = render(&A2aError::VersionNotSupported, Binding::HttpJson, None);
        assert_eq!(r.status, 400);
        let b = body(&r);
        assert!(b.get("jsonrpc").is_none());
        assert_eq!(b["error"]["code"], 400);
        let d = &b["error"]["details"][0];
        assert_eq!(d["@type"], "type.googleapis.com/google.rpc.ErrorInfo");
        assert_eq!(d["reason"], "VERSION_NOT_SUPPORTED");
        assert_eq!(d["domain"], "a2a-protocol.org");
    }

    #[test]
    fn task_not_found_code_minus_32001() {
        let r = render(&A2aError::TaskNotFound, Binding::JsonRpc, None);
        let b = body(&r);
        assert_eq!(b["error"]["code"], -32001);
        assert_eq!(b["id"], Value::Null);
        assert_eq!(b["error"]["data"][0]["reason"], "TASK_NOT_FOUND");
        let r = render(&A2aError::TaskNotFound, Binding::HttpJson, None);
        assert_eq!(r.status, 404);
    }

    #[test]
    fn invalid_json_is_parse_error() {
        let r = render(&A2aError::ParseError, Binding::JsonRpc, None);
        assert_eq!(r.status, 200);
        let b = body(&r);
        assert_eq!(b["error"]["code"], -32700);
        assert_eq!(b["error"]["data"][0]["reason"], "PARSE_ERROR");
    }

    #[test]
    fn codes_and_statuses_table() {
        let cases: Vec<(A2aError, i64, u32, &str)> = vec![
            (A2aError::MethodNotFound, -32601, 404, "METHOD_NOT_FOUND"),
            (A2aError::InvalidParams("x".into()), -32602, 400, "INVALID_PARAMS"),
            (A2aError::InvalidRequest("x".into()), -32600, 400, "INVALID_REQUEST"),
            (A2aError::TaskNotCancelable, -32002, 409, "TASK_NOT_CANCELLABLE"),
            (A2aError::UnsupportedOperation("x".into()), -32004, 400, "UNSUPPORTED_OPERATION"),
            (A2aError::Internal("x".into()), -32603, 500, "INTERNAL"),
            (A2aError::Upstream("x".into()), -32603, 502, "UPSTREAM_ERROR"),
            (A2aError::UpstreamAuth, -32603, 502, "UPSTREAM_AUTH_FAILED"),
            (A2aError::RateLimited { retry_after_s: Some(3) }, -32029, 429, "RESOURCE_EXHAUSTED"),
            (A2aError::PayloadTooLarge, -32600, 413, "PAYLOAD_TOO_LARGE"),
            (A2aError::PushNotificationNotSupported, -32003, 400, "PUSH_NOTIFICATION_NOT_SUPPORTED"),
            (A2aError::UpstreamProtocol, -32603, 502, "UPSTREAM_PROTOCOL"),
        ];
        for (e, code, status, reason) in cases {
            let b = body(&render(&e, Binding::JsonRpc, None));
            assert_eq!(b["error"]["code"], code, "{reason}");
            assert_eq!(b["error"]["data"][0]["reason"], reason);
            let r = render(&e, Binding::HttpJson, None);
            assert_eq!(r.status, status, "{reason}");
            assert_eq!(body(&r)["error"]["code"], status);
        }
    }

    #[test]
    fn standard_reasons_use_a2a_domain_bridge_reasons_use_bridge_domain() {
        let standard = [
            A2aError::VersionNotSupported,
            A2aError::MethodNotFound,
            A2aError::InvalidParams("x".into()),
            A2aError::TaskNotFound,
            A2aError::TaskNotCancelable,
            A2aError::PushNotificationNotSupported,
            A2aError::UnsupportedOperation("x".into()),
            A2aError::Internal("x".into()),
            A2aError::ParseError,
            A2aError::InvalidRequest("x".into()),
        ];
        let bridge = [
            A2aError::UpstreamAuth,
            A2aError::RateLimited { retry_after_s: None },
            A2aError::Upstream("x".into()),
            A2aError::UpstreamProtocol,
            A2aError::PayloadTooLarge,
        ];
        for (errs, domain) in [(&standard[..], "a2a-protocol.org"), (&bridge[..], "fin-agent-a2a-bridge")] {
            for e in errs {
                for binding in [Binding::JsonRpc, Binding::HttpJson] {
                    let b = body(&render(e, binding, None));
                    let info = if binding == Binding::JsonRpc { &b["error"]["data"][0] } else { &b["error"]["details"][0] };
                    assert_eq!(info["domain"], domain, "{e:?}");
                }
            }
        }
    }

    #[test]
    fn push_not_supported_is_unimplemented_on_http_json() {
        let b = body(&render(&A2aError::PushNotificationNotSupported, Binding::HttpJson, None));
        assert_eq!(b["error"]["status"], "UNIMPLEMENTED");
        assert_eq!(b["error"]["details"][0]["reason"], "PUSH_NOTIFICATION_NOT_SUPPORTED");
    }

    #[test]
    fn rate_limited_carries_retry_after_metadata() {
        let e = A2aError::RateLimited { retry_after_s: Some(3) };
        let b = body(&render(&e, Binding::JsonRpc, None));
        assert_eq!(b["error"]["data"][0]["metadata"]["retryAfterSeconds"], "3");
    }

    #[test]
    fn detail_text_goes_in_metadata() {
        let e = A2aError::InvalidParams("missing id".into());
        let b = body(&render(&e, Binding::JsonRpc, None));
        assert_eq!(b["error"]["data"][0]["metadata"]["detail"], "missing id");
    }
}
