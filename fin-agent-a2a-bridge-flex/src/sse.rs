// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Server-sent-events framing helpers.
//!
//! One frame per stream event. JSON-RPC wraps the `StreamResponse` in the response envelope
//! (carrying the request id); HTTP+JSON sends the bare `StreamResponse`.

use serde_json::{json, Value};

use crate::a2a::error::A2aError;
use crate::a2a::route::{Binding, Call};
use crate::a2a::types::StreamResponse;

/// The SSE body for `events`, framed for the call's binding.
pub fn body(call: &Call, events: &[StreamResponse]) -> Result<String, A2aError> {
    let mut out = String::new();
    for event in events {
        let result = serde_json::to_value(event).map_err(|_| A2aError::Internal("internal error".into()))?;
        let payload: Value = match call.binding {
            Binding::JsonRpc => json!({
                "jsonrpc": "2.0",
                "id": call.rpc_id.clone().unwrap_or(Value::Null),
                "result": result,
            }),
            Binding::HttpJson => result,
        };
        out.push_str("data: ");
        out.push_str(&payload.to_string());
        out.push_str("\n\n");
    }
    Ok(out)
}
