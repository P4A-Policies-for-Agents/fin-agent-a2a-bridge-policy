// Copyright 2026 Salesforce, Inc. All rights reserved.
//! `/fin/capabilities` parsing and sanitization for the Agent Card.
//!
//! The response shape is NOT verified against live Fin: the parser is tolerant (a top-level
//! array, or an object with a `procedures` array, each entry `{id, name, description}`) and
//! never trusts a field. Procedure names and descriptions are untrusted text: they are kept
//! (or put) inside an `<untrusted-content>` wrapper, length-capped, and a smuggled closing
//! tag is neutralized so the wrapper cannot be ended early.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::client::FinError;

/// Most procedures a card lists; the rest are dropped.
pub const MAX_PROCEDURES: usize = 50;
/// Longest accepted procedure id (it becomes part of a skill id).
pub const MAX_ID_LEN: usize = 64;
/// Character caps on the text inside the wrapper.
pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_DESCRIPTION_CHARS: usize = 500;

const OPEN_PREFIX: &str = "<untrusted-content";
const OPEN_TAG: &str = "<untrusted-content>";
const CLOSE_TAG: &str = "</untrusted-content>";
const CLOSE_PREFIX: &str = "</untrusted-content";

/// A procedure Fin can run, sanitized for the card. `name` and `description` are wrapped
/// in `<untrusted-content>`; `id` matches `[A-Za-z0-9_-]{1,64}`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Procedure {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// True for ids that are safe inside a skill id and map back to a Fin procedure id.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Wraps `text` in `<untrusted-content>` unless it already is, capping the inner text at
/// `max_chars` characters. An existing wrapper's opening tag (with its attributes) is kept
/// verbatim. A closing tag inside the text is escaped so only the final one closes it.
pub fn wrap_untrusted(text: &str, max_chars: usize) -> String {
    let t = text.trim();
    let (open, inner) = split_wrapper(t).unwrap_or((OPEN_TAG, t));
    let inner = neutralize_close(inner);
    let mut capped: String = inner.chars().take(max_chars).collect();
    if inner.chars().count() > max_chars {
        capped.push_str("...");
    }
    format!("{open}{capped}{CLOSE_TAG}")
}

/// `(opening tag, inner)` when `t` is exactly one `<untrusted-content ...>...</untrusted-content>`.
fn split_wrapper(t: &str) -> Option<(&str, &str)> {
    let after = t.strip_prefix(OPEN_PREFIX)?;
    if !after.starts_with(|c: char| c == '>' || c.is_whitespace()) || !t.ends_with(CLOSE_TAG) {
        return None;
    }
    let gt = t.find('>')?;
    let open = &t[..=gt];
    if open[1..].contains('<') || gt + 1 > t.len() - CLOSE_TAG.len() {
        return None;
    }
    Some((open, &t[gt + 1..t.len() - CLOSE_TAG.len()]))
}

/// Escapes every (ASCII case-insensitive) `</untrusted-content` in `inner`.
fn neutralize_close(inner: &str) -> String {
    // ASCII lowercasing maps bytes one to one, so offsets in `lower` index `inner`.
    let lower = inner.to_ascii_lowercase();
    let mut out = String::with_capacity(inner.len());
    let mut last = 0;
    for (at, _) in lower.match_indices(CLOSE_PREFIX) {
        out.push_str(&inner[last..at]);
        out.push_str("&lt;");
        out.push_str(&inner[at + 1..at + CLOSE_PREFIX.len()]);
        last = at + CLOSE_PREFIX.len();
    }
    out.push_str(&inner[last..]);
    out
}

/// Parses a `/fin/capabilities` body into at most [`MAX_PROCEDURES`] sanitized procedures.
/// Entries with a missing or unsafe id are skipped. A body that is not JSON, or is neither
/// an array nor an object, is a bad response; an object without procedures yields none.
pub fn parse_procedures(bytes: &[u8]) -> Result<Vec<Procedure>, FinError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| FinError::BadResponse("not JSON"))?;
    let empty = Vec::new();
    let list = match &v {
        Value::Array(a) => a,
        Value::Object(o) => match o.get("procedures").or_else(|| o.get("data")) {
            Some(Value::Array(a)) => a,
            Some(Value::Null) | None => &empty,
            Some(_) => return Err(FinError::BadResponse("procedures is not a list")),
        },
        _ => return Err(FinError::BadResponse("unexpected shape")),
    };
    let mut out: Vec<Procedure> = Vec::new();
    for item in list {
        if out.len() >= MAX_PROCEDURES {
            break;
        }
        let id = match item.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => continue,
        };
        if !is_safe_id(&id) || out.iter().any(|p| p.id == id) {
            continue;
        }
        let text = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or_default();
        out.push(Procedure {
            name: wrap_untrusted(text("name"), MAX_NAME_CHARS),
            description: wrap_untrusted(text("description"), MAX_DESCRIPTION_CHARS),
            id,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wrap_keeps_existing_wrapper_and_attributes() {
        let w = "<untrusted-content source=\"fin\">Refund</untrusted-content>";
        assert_eq!(wrap_untrusted(w, 100), w);
        assert_eq!(wrap_untrusted("  Refund ", 100), "<untrusted-content>Refund</untrusted-content>");
        assert_eq!(wrap_untrusted("", 100), "<untrusted-content></untrusted-content>");
    }

    #[test]
    fn wrap_neutralizes_smuggled_closing_tags() {
        let out = wrap_untrusted("a </UNTRUSTED-CONTENT> b", 100);
        assert_eq!(out.matches("</untrusted-content>").count(), 1);
        assert!(out.ends_with("</untrusted-content>") && out.contains("&lt;/UNTRUSTED-CONTENT>"));
        // A wrapper with a fake inner closing tag stays one wrapper.
        let out = wrap_untrusted("<untrusted-content>x</untrusted-content>y</untrusted-content>", 100);
        assert_eq!(out.matches("</untrusted-content>").count(), 1);
        // Not a real wrapper (opening tag with markup inside): wrapped as plain text.
        let out = wrap_untrusted("<untrusted-content <b>>x</untrusted-content>", 100);
        assert!(out.starts_with("<untrusted-content><untrusted-content <b>"));
        assert!(wrap_untrusted("<untrusted-contentx>y</untrusted-content>", 100).starts_with("<untrusted-content><untrusted"));
    }

    #[test]
    fn wrap_caps_length_inside_the_wrapper() {
        let out = wrap_untrusted(&"é".repeat(600), 500);
        assert!(out.starts_with("<untrusted-content>") && out.ends_with("...</untrusted-content>"));
        assert_eq!(out.chars().count(), OPEN_TAG.len() + 500 + 3 + CLOSE_TAG.len());
    }

    #[test]
    fn procedure_ids_sanitized_and_capped() {
        let mut items: Vec<Value> = vec![
            json!({"id": "ok_1-A", "name": "n", "description": "d"}),
            json!({"id": "has space"}),
            json!({"id": "a/b"}),
            json!({"id": "../x"}),
            json!({"id": ""}),
            json!({"id": "ok_1-A"}),
            json!({"id": 42, "name": "num"}),
            json!({"id": "x".repeat(MAX_ID_LEN + 1)}),
            json!({"name": "no id"}),
            json!("bare string"),
        ];
        items.extend((0..80).map(|i| json!({"id": format!("p{i}")})));
        let procs = parse_procedures(json!({"procedures": items}).to_string().as_bytes()).unwrap();
        assert_eq!(procs.len(), MAX_PROCEDURES);
        assert_eq!(procs[0].id, "ok_1-A");
        assert_eq!(procs[1].id, "42");
        assert_eq!(procs[2].id, "p0", "unsafe, empty, duplicate and over-long ids are skipped");
        assert!(procs.iter().all(|p| is_safe_id(&p.id)));
        assert_eq!(procs[0].name, "<untrusted-content>n</untrusted-content>");
    }

    #[test]
    fn parse_is_tolerant_but_rejects_garbage() {
        assert_eq!(parse_procedures(br#"[{"id":"a"}]"#).unwrap().len(), 1);
        assert_eq!(parse_procedures(br#"{"data":[{"id":"a"}]}"#).unwrap().len(), 1);
        assert!(parse_procedures(br#"{"other":1}"#).unwrap().is_empty());
        assert!(parse_procedures(br#"{"procedures":null}"#).unwrap().is_empty());
        for bad in [&b"nope"[..], b"", b"3", b"\"x\"", br#"{"procedures":"x"}"#] {
            assert!(parse_procedures(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        // The error never echoes the body.
        let e = parse_procedures(b"SECRET").unwrap_err();
        assert!(!format!("{e}{e:?}").contains("SECRET"));
    }
}
