// Copyright 2026 Salesforce, Inc. All rights reserved.
//! JSON-RPC and HTTP+JSON route classification for A2A v1.0.

use super::error::A2aError;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    JsonRpc,
    HttpJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    SendMessage,
    SendStreamingMessage,
    GetTask,
    ListTasks,
    CancelTask,
    SubscribeToTask,
    CreatePush,
    GetPush,
    ListPush,
    DeletePush,
    GetExtendedAgentCard,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub binding: Binding,
    pub op: Op,
    pub task_id: Option<String>,
    pub config_id: Option<String>,
    pub rpc_id: Option<Value>,
    pub params: Value,
}

/// A request on the A2A base path that cannot be served; render with `error::render`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reject {
    pub binding: Binding,
    pub rpc_id: Option<Value>,
    pub error: A2aError,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Classification {
    A2a(Call),
    /// JSON-RPC call using a v0.3 slash-style method name.
    LegacyMethod,
    NotA2a,
    /// Under the A2A base but malformed or unknown (parse error, bad envelope,
    /// unknown method or route).
    Reject(Reject),
}

// JSON-RPC v1.0 method names.
const M_SEND: &str = "SendMessage";
const M_STREAM: &str = "SendStreamingMessage";
const M_GET: &str = "GetTask";
const M_LIST: &str = "ListTasks";
const M_CANCEL: &str = "CancelTask";
const M_SUBSCRIBE: &str = "SubscribeToTask";
const M_PUSH_CREATE: &str = "CreateTaskPushNotificationConfig";
const M_PUSH_GET: &str = "GetTaskPushNotificationConfig";
const M_PUSH_LIST: &str = "ListTaskPushNotificationConfigs";
const M_PUSH_DELETE: &str = "DeleteTaskPushNotificationConfig";
const M_CARD: &str = "GetExtendedAgentCard";

fn op_for_method(m: &str) -> Option<Op> {
    Some(match m {
        M_SEND => Op::SendMessage,
        M_STREAM => Op::SendStreamingMessage,
        M_GET => Op::GetTask,
        M_LIST => Op::ListTasks,
        M_CANCEL => Op::CancelTask,
        M_SUBSCRIBE => Op::SubscribeToTask,
        M_PUSH_CREATE => Op::CreatePush,
        M_PUSH_GET => Op::GetPush,
        M_PUSH_LIST => Op::ListPush,
        M_PUSH_DELETE => Op::DeletePush,
        M_CARD => Op::GetExtendedAgentCard,
        _ => return None,
    })
}

/// Best-effort extraction of the JSON-RPC `id` from a body (for rendering errors on
/// requests classified as `LegacyMethod`).
pub fn jsonrpc_id(body: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(body).ok()?.get("id").cloned()
}

fn reject(binding: Binding, rpc_id: Option<Value>, error: A2aError) -> Classification {
    Classification::Reject(Reject { binding, rpc_id, error })
}

/// Classify a request. `base` is the policy's A2A base path (`/` or e.g. `/a2a`).
/// `path` may include a query string. Callers apply the version gate first.
pub fn classify(http_method: &str, path: &str, base: &str, body: &[u8]) -> Classification {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let base = base.trim_end_matches('/');
    let rest = match path_only.strip_prefix(base) {
        Some(r) if r.is_empty() || r.starts_with('/') => r,
        _ => return Classification::NotA2a,
    };
    let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return if http_method.eq_ignore_ascii_case("POST") {
            classify_jsonrpc(body)
        } else {
            Classification::NotA2a
        };
    }
    classify_rest(&http_method.to_ascii_uppercase(), &segs, query, body)
}

fn classify_jsonrpc(body: &[u8]) -> Classification {
    let v: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return reject(Binding::JsonRpc, None, A2aError::ParseError),
    };
    let id = v.get("id").cloned();
    if v.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return reject(Binding::JsonRpc, id, A2aError::InvalidRequest("jsonrpc must be \"2.0\"".into()));
    }
    let Some(method) = v.get("method").and_then(Value::as_str) else {
        return reject(Binding::JsonRpc, id, A2aError::InvalidRequest("method is required".into()));
    };
    let Some(op) = op_for_method(method) else {
        // v0.3 names are slash-delimited (message/send, tasks/get, agent/card, ...).
        return if method.contains('/') {
            Classification::LegacyMethod
        } else {
            reject(Binding::JsonRpc, id, A2aError::MethodNotFound)
        };
    };
    let params = match v.get("params") {
        Some(p) if !p.is_null() => p.clone(),
        _ => Value::Object(Map::new()),
    };
    let str_of = |k: &str| params.get(k).and_then(Value::as_str).map(str::to_owned);
    let (task_id, config_id) = match op {
        Op::GetTask | Op::CancelTask | Op::SubscribeToTask => (str_of("id"), None),
        Op::CreatePush | Op::ListPush => (str_of("taskId"), None),
        Op::GetPush | Op::DeletePush => (str_of("taskId"), str_of("id")),
        _ => (None, None),
    };
    Classification::A2a(Call { binding: Binding::JsonRpc, op, task_id, config_id, rpc_id: id, params })
}

struct Route {
    op: Op,
    verb: &'static str,
    task_id: Option<String>,
    config_id: Option<String>,
}

/// Match bare route segments. `Err(true)` = path known but verb wrong; `Err(false)` = no match.
fn match_route(verb: &str, segs: &[&str]) -> Result<Route, bool> {
    let mk = |op, v: &'static str, t: Option<&str>, c: Option<&str>| {
        if verb == v {
            Ok(Route { op, verb: v, task_id: t.map(str::to_owned), config_id: c.map(str::to_owned) })
        } else {
            Err(true)
        }
    };
    match segs {
        ["message:send"] => mk(Op::SendMessage, "POST", None, None),
        ["message:stream"] => mk(Op::SendStreamingMessage, "POST", None, None),
        ["extendedAgentCard"] => mk(Op::GetExtendedAgentCard, "GET", None, None),
        ["tasks"] => mk(Op::ListTasks, "GET", None, None),
        ["tasks", last] => {
            if let Some(id) = last.strip_suffix(":cancel").filter(|i| !i.is_empty()) {
                mk(Op::CancelTask, "POST", Some(id), None)
            } else if let Some(id) = last.strip_suffix(":subscribe").filter(|i| !i.is_empty()) {
                mk(Op::SubscribeToTask, "POST", Some(id), None)
            } else if last.contains(':') {
                Err(false)
            } else {
                mk(Op::GetTask, "GET", Some(last), None)
            }
        }
        ["tasks", tid, "pushNotificationConfigs"] if !tid.contains(':') => {
            match verb {
                "GET" => mk(Op::ListPush, "GET", Some(tid), None),
                _ => mk(Op::CreatePush, "POST", Some(tid), None),
            }
        }
        ["tasks", tid, "pushNotificationConfigs", cid] if !tid.contains(':') => match verb {
            "DELETE" => mk(Op::DeletePush, "DELETE", Some(tid), Some(cid)),
            _ => mk(Op::GetPush, "GET", Some(tid), Some(cid)),
        },
        _ => Err(false),
    }
}

fn classify_rest(verb: &str, segs: &[&str], query: &str, body: &[u8]) -> Classification {
    // Bare route first, then a single tenant prefix (`/{tenant}/<bare>`).
    let mut res = match_route(verb, segs);
    if res.is_err() && segs.len() >= 2 {
        let alt = match_route(verb, &segs[1..]);
        if alt.is_ok() || matches!(alt, Err(true)) && matches!(res, Err(false)) {
            res = alt;
        }
    }
    let route = match res {
        Ok(r) => r,
        Err(_) => return reject(Binding::HttpJson, None, A2aError::MethodNotFound),
    };
    let params = if route.verb == "POST" {
        if body.iter().all(u8::is_ascii_whitespace) {
            Value::Object(Map::new())
        } else {
            match serde_json::from_slice::<Value>(body) {
                Ok(v) => v,
                Err(_) => return reject(Binding::HttpJson, None, A2aError::ParseError),
            }
        }
    } else {
        query_params(query)
    };
    Classification::A2a(Call {
        binding: Binding::HttpJson,
        op: route.op,
        task_id: route.task_id,
        config_id: route.config_id,
        rpc_id: None,
        params,
    })
}

/// Query string to a flat JSON object of strings. Keys and values are percent-decoded
/// (`%XX`, with `+` as a space per form encoding); invalid escapes are kept literally and
/// invalid UTF-8 is replaced.
fn query_params(query: &str) -> Value {
    let mut m = Map::new();
    for kv in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        m.insert(percent_decode(k), Value::String(percent_decode(v)));
    }
    Value::Object(m)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push(h << 4 | l);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "/a2a";

    fn rpc(method: &str, params: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})).unwrap()
    }

    fn call(c: Classification) -> Call {
        match c {
            Classification::A2a(c) => c,
            other => panic!("expected A2a, got {other:?}"),
        }
    }

    fn rest(verb: &str, path: &str, body: &[u8]) -> Call {
        call(classify(verb, path, BASE, body))
    }

    #[test]
    fn legacy_message_send_is_legacy_method() {
        let c = classify("POST", "/a2a", BASE, &rpc("message/send", json!({})));
        assert!(matches!(c, Classification::LegacyMethod));
        for m in ["tasks/get", "tasks/cancel", "agent/getAuthenticatedExtendedCard", "tasks/pushNotificationConfig/set"] {
            assert!(matches!(classify("POST", "/a2a", BASE, &rpc(m, json!({}))), Classification::LegacyMethod), "{m}");
        }
    }

    #[test]
    fn jsonrpc_send_message_classified() {
        let c = call(classify("POST", "/a2a", BASE, &rpc("SendMessage", json!({"message":{"messageId":"m"}}))));
        assert_eq!(c.binding, Binding::JsonRpc);
        assert_eq!(c.op, Op::SendMessage);
        assert_eq!(c.rpc_id, Some(json!(1)));
        assert_eq!(c.params["message"]["messageId"], "m");
    }

    #[test]
    fn jsonrpc_all_methods_map() {
        let cases = [
            ("SendStreamingMessage", Op::SendStreamingMessage),
            ("GetTask", Op::GetTask),
            ("ListTasks", Op::ListTasks),
            ("CancelTask", Op::CancelTask),
            ("SubscribeToTask", Op::SubscribeToTask),
            ("CreateTaskPushNotificationConfig", Op::CreatePush),
            ("GetTaskPushNotificationConfig", Op::GetPush),
            ("ListTaskPushNotificationConfigs", Op::ListPush),
            ("DeleteTaskPushNotificationConfig", Op::DeletePush),
            ("GetExtendedAgentCard", Op::GetExtendedAgentCard),
        ];
        for (m, op) in cases {
            let c = call(classify("POST", "/a2a/", BASE, &rpc(m, json!({"id":"t1"}))));
            assert_eq!(c.op, op, "{m}");
        }
    }

    #[test]
    fn jsonrpc_task_id_extracted() {
        let c = call(classify("POST", "/a2a", BASE, &rpc("GetTask", json!({"id":"t9"}))));
        assert_eq!(c.task_id.as_deref(), Some("t9"));
        let c = call(classify("POST", "/a2a", BASE, &rpc("GetTaskPushNotificationConfig", json!({"taskId":"t9","id":"c1"}))));
        assert_eq!(c.task_id.as_deref(), Some("t9"));
        assert_eq!(c.config_id.as_deref(), Some("c1"));
    }

    #[test]
    fn jsonrpc_unknown_method_is_method_not_found() {
        let c = classify("POST", "/a2a", BASE, &rpc("Frobnicate", json!({})));
        match c {
            Classification::Reject(r) => {
                assert_eq!(r.error, crate::a2a::error::A2aError::MethodNotFound);
                assert_eq!(r.binding, Binding::JsonRpc);
                assert_eq!(r.rpc_id, Some(json!(1)));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn invalid_json_is_parse_error() {
        match classify("POST", "/a2a", BASE, b"{not json") {
            Classification::Reject(r) => {
                assert_eq!(r.error, crate::a2a::error::A2aError::ParseError);
                assert_eq!(r.binding, Binding::JsonRpc);
            }
            other => panic!("{other:?}"),
        }
        match classify("POST", "/a2a", BASE, b"") {
            Classification::Reject(r) => assert_eq!(r.error, crate::a2a::error::A2aError::ParseError),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn jsonrpc_bad_envelope_is_invalid_request() {
        let b = serde_json::to_vec(&json!({"jsonrpc":"1.0","id":1,"method":"GetTask"})).unwrap();
        assert!(matches!(
            classify("POST", "/a2a", BASE, &b),
            Classification::Reject(Reject { error: crate::a2a::error::A2aError::InvalidRequest(_), .. })
        ));
        let b = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1})).unwrap();
        assert!(matches!(
            classify("POST", "/a2a", BASE, &b),
            Classification::Reject(Reject { error: crate::a2a::error::A2aError::InvalidRequest(_), .. })
        ));
    }

    #[test]
    fn rest_message_send() {
        let c = rest("POST", "/a2a/message:send", br#"{"message":{"messageId":"m"}}"#);
        assert_eq!((c.binding, c.op), (Binding::HttpJson, Op::SendMessage));
        assert_eq!(c.params["message"]["messageId"], "m");
        assert!(c.rpc_id.is_none());
    }

    #[test]
    fn rest_message_stream() {
        assert_eq!(rest("POST", "/a2a/message:stream", b"{}").op, Op::SendStreamingMessage);
    }

    #[test]
    fn rest_list_tasks_with_query() {
        let c = rest("GET", "/a2a/tasks?pageSize=5&contextId=c1", b"");
        assert_eq!(c.op, Op::ListTasks);
        assert_eq!(c.params["pageSize"], "5");
        assert_eq!(c.params["contextId"], "c1");
    }

    #[test]
    fn query_values_are_percent_decoded() {
        let c = rest("GET", "/a2a/tasks?contextId=a%2Fb%3Ac&status=TASK_STATE_WORKING&x=a+b&bad=%zz%4", b"");
        assert_eq!(c.params["contextId"], "a/b:c");
        assert_eq!(c.params["status"], "TASK_STATE_WORKING");
        assert_eq!(c.params["x"], "a b");
        assert_eq!(c.params["bad"], "%zz%4");
    }

    #[test]
    fn rest_get_task() {
        let c = rest("GET", "/a2a/tasks/t1", b"");
        assert_eq!(c.op, Op::GetTask);
        assert_eq!(c.task_id.as_deref(), Some("t1"));
    }

    #[test]
    fn rest_cancel_task() {
        let c = rest("POST", "/a2a/tasks/t1:cancel", b"{}");
        assert_eq!(c.op, Op::CancelTask);
        assert_eq!(c.task_id.as_deref(), Some("t1"));
    }

    #[test]
    fn rest_subscribe_task() {
        let c = rest("POST", "/a2a/tasks/t1:subscribe", b"");
        assert_eq!(c.op, Op::SubscribeToTask);
        assert_eq!(c.task_id.as_deref(), Some("t1"));
    }

    #[test]
    fn rest_push_config_routes() {
        let c = rest("POST", "/a2a/tasks/t1/pushNotificationConfigs", br#"{"url":"https://x"}"#);
        assert_eq!((c.op, c.task_id.as_deref()), (Op::CreatePush, Some("t1")));
        let c = rest("GET", "/a2a/tasks/t1/pushNotificationConfigs", b"");
        assert_eq!(c.op, Op::ListPush);
        let c = rest("GET", "/a2a/tasks/t1/pushNotificationConfigs/c1", b"");
        assert_eq!((c.op, c.config_id.as_deref()), (Op::GetPush, Some("c1")));
        let c = rest("DELETE", "/a2a/tasks/t1/pushNotificationConfigs/c1", b"");
        assert_eq!((c.op, c.task_id.as_deref(), c.config_id.as_deref()), (Op::DeletePush, Some("t1"), Some("c1")));
    }

    #[test]
    fn rest_extended_agent_card() {
        assert_eq!(rest("GET", "/a2a/extendedAgentCard", b"").op, Op::GetExtendedAgentCard);
    }

    #[test]
    fn rest_tenant_prefixed() {
        assert_eq!(call(classify("POST", "/a2a/t1/message:send", BASE, b"{}")).op, Op::SendMessage);
        let c = rest("POST", "/a2a/t1/tasks/x:cancel", b"{}");
        assert_eq!((c.op, c.task_id.as_deref()), (Op::CancelTask, Some("x")));
        assert_eq!(rest("GET", "/a2a/t1/tasks", b"").op, Op::ListTasks);
    }

    #[test]
    fn root_base_works() {
        let c = call(classify("POST", "/message:send", "/", b"{}"));
        assert_eq!(c.op, Op::SendMessage);
        let c = call(classify("POST", "/", "/", &rpc("SendMessage", json!({}))));
        assert_eq!(c.binding, Binding::JsonRpc);
    }

    #[test]
    fn unknown_rest_route_under_base_is_method_not_found() {
        for (v, p) in [("GET", "/a2a/nope"), ("POST", "/a2a/tasks/t1:explode"), ("PUT", "/a2a/message:send"), ("GET", "/a2a/message:send")] {
            match classify(v, p, BASE, b"") {
                Classification::Reject(r) => {
                    assert_eq!(r.error, crate::a2a::error::A2aError::MethodNotFound, "{v} {p}");
                    assert_eq!(r.binding, Binding::HttpJson);
                }
                other => panic!("{v} {p}: {other:?}"),
            }
        }
    }

    #[test]
    fn rest_invalid_json_body_is_parse_error() {
        assert!(matches!(
            classify("POST", "/a2a/message:send", BASE, b"{oops"),
            Classification::Reject(Reject { error: crate::a2a::error::A2aError::ParseError, .. })
        ));
    }

    #[test]
    fn outside_base_is_not_a2a() {
        assert!(matches!(classify("POST", "/other/message:send", BASE, b"{}"), Classification::NotA2a));
        assert!(matches!(classify("POST", "/a2ab/message:send", BASE, b"{}"), Classification::NotA2a));
        assert!(matches!(classify("GET", "/a2a", BASE, b""), Classification::NotA2a));
    }

    #[test]
    fn jsonrpc_id_helper() {
        assert_eq!(jsonrpc_id(&rpc("X", json!({}))), Some(json!(1)));
        assert_eq!(jsonrpc_id(b"garbage"), None);
    }
}
