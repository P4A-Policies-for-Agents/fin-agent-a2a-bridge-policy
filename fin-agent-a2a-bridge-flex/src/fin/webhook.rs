// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Fin webhook signature verification and payload parsing.

use crate::fin::model::{EventKind, FinEvent, FinStatus, Source};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use std::fmt;
use subtle::ConstantTimeEq;

/// Header carrying the hex HMAC-SHA256 of the raw request body.
pub const SIGNATURE_HEADER: &str = "x-fin-agent-api-webhook-signature";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookError {
    InvalidJson,
    MissingField(&'static str),
    UnknownEvent(String),
    UnknownStatus(String),
    InvalidTimestamp,
}

impl fmt::Display for WebhookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebhookError::InvalidJson => write!(f, "webhook body is not a JSON object"),
            WebhookError::MissingField(n) => write!(f, "webhook field '{n}' is missing or invalid"),
            WebhookError::UnknownEvent(n) => write!(f, "unsupported webhook event '{n}'"),
            WebhookError::UnknownStatus(s) => write!(f, "unknown Fin status '{s}'"),
            WebhookError::InvalidTimestamp => write!(f, "webhook timestamp is invalid"),
        }
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    b.chunks(2)
        .map(|p| match p {
            [hi, lo] => Some(hex_val(*hi)? << 4 | hex_val(*lo)?),
            _ => None,
        })
        .collect()
}

/// Verify `header` (bare or `sha256=`-prefixed hex, any case) against HMAC-SHA256(secret, body).
pub fn verify_signature(secret: &[u8], body: &[u8], header: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let h = header.trim();
    let hex = match h.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("sha256=") => h.get(7..).unwrap_or(""),
        _ => h,
    };
    let provided = match decode_hex(hex) {
        Some(p) if !p.is_empty() => p,
        _ => return false,
    };
    let mut mac = match Hmac::<Sha256>::new_from_slice(secret) {
        Ok(m) => m,
        Err(_) => return false,
    };
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    expected.as_slice().ct_eq(provided.as_slice()).into()
}

/// Milliseconds since the epoch from a JSON number, a numeric string or an RFC 3339 string.
pub fn parse_timestamp_ms(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let s = s.trim();
            s.parse::<u64>().ok().or_else(|| parse_rfc3339_ms(s))
        }
        _ => None,
    }
}

fn digits(s: &str, len: usize) -> Option<u64> {
    if s.len() == len && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

/// Minimal RFC 3339 parser (`YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`), pre-1970 rejected.
fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let (date, rest) = s.split_once(['T', 't'])?;
    let mut d = date.split('-');
    let (y, mo, da) = (digits(d.next()?, 4)?, digits(d.next()?, 2)?, digits(d.next()?, 2)?);
    if d.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&da) {
        return None;
    }
    let (time, offset_s): (&str, i64) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
        (t, 0)
    } else {
        let idx = rest.rfind(['+', '-'])?;
        let (t, off) = rest.split_at(idx);
        let sign: i64 = if off.starts_with('+') { 1 } else { -1 };
        let (oh, om) = off.get(1..)?.split_once(':')?;
        (t, sign * (digits(oh, 2)? as i64 * 3600 + digits(om, 2)? as i64 * 60))
    };
    let (hms, frac) = match time.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (time, None),
    };
    let mut t = hms.split(':');
    let (h, mi, se) = (digits(t.next()?, 2)?, digits(t.next()?, 2)?, digits(t.next()?, 2)?);
    if t.next().is_some() || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let ms = match frac {
        None => 0,
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let first3: String = f.chars().chain("000".chars()).take(3).collect();
            first3.parse::<u64>().ok()?
        }
        Some(_) => return None,
    };
    // days from civil (Howard Hinnant)
    let (y, m, d) = (y as i64, mo as i64, da as i64);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + (h * 3600 + mi * 60 + se) as i64 - offset_s;
    if secs < 0 {
        return None;
    }
    Some(secs as u64 * 1000 + ms)
}

fn str_field<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.get(name).and_then(Value::as_str)
}

fn status_of(s: &str) -> Result<FinStatus, WebhookError> {
    FinStatus::parse(s).ok_or_else(|| WebhookError::UnknownStatus(s.chars().take(40).collect()))
}

fn parse_sources(msg: &Value) -> Vec<Source> {
    msg.get("sources")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|s| Source {
                    title: str_field(s, "title").unwrap_or_default().to_string(),
                    kind: str_field(s, "type").unwrap_or_default().to_string(),
                    url: str_field(s, "url").unwrap_or_default().to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parse a verified webhook body into a normalized event. Never panics.
pub fn parse_event(bytes: &[u8]) -> Result<FinEvent, WebhookError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| WebhookError::InvalidJson)?;
    if !v.is_object() {
        return Err(WebhookError::InvalidJson);
    }
    let name = str_field(&v, "event_name").ok_or(WebhookError::MissingField("event_name"))?;
    let conversation_id = str_field(&v, "conversation_id")
        .filter(|s| !s.is_empty())
        .ok_or(WebhookError::MissingField("conversation_id"))?;
    let ts = v.get("created_at_ms").ok_or(WebhookError::MissingField("created_at_ms"))?;
    let created_at_ms = parse_timestamp_ms(ts).ok_or(WebhookError::InvalidTimestamp)?;

    let kind = match name {
        "fin_replied" => {
            let msg = v.get("message").filter(|m| m.is_object()).ok_or(WebhookError::MissingField("message"))?;
            let body = str_field(msg, "body").ok_or(WebhookError::MissingField("message.body"))?;
            // Docs: absent `format` means the body is HTML.
            let format = str_field(msg, "format").unwrap_or("html");
            // An unrecognised status must not drop the reply body.
            let status = str_field(&v, "status").and_then(FinStatus::parse);
            EventKind::Replied {
                body: body.to_string(),
                format: format.to_string(),
                sources: parse_sources(msg),
                status,
            }
        }
        "fin_status_updated" => {
            let status = status_of(str_field(&v, "status").ok_or(WebhookError::MissingField("status"))?)?;
            EventKind::StatusUpdated { status, reason: str_field(&v, "reason").map(str::to_string) }
        }
        "csat_requested" => EventKind::CsatRequested,
        other => return Err(WebhookError::UnknownEvent(other.chars().take(40).collect())),
    };
    Ok(FinEvent::new(conversation_id, created_at_ms, kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fin::model::{EventKind, FinStatus};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn verify_signature_accepts_bare_and_prefixed_hex_any_case() {
        let body = br#"{"event_name":"fin_replied"}"#;
        let good = sign(b"s3cret", body);
        assert!(verify_signature(b"s3cret", body, &good));
        assert!(verify_signature(b"s3cret", body, &format!("sha256={good}")));
        assert!(verify_signature(b"s3cret", body, &good.to_uppercase()));
        assert!(verify_signature(b"s3cret", body, &format!("SHA256={}", good.to_uppercase())));
        assert!(verify_signature(b"s3cret", body, &format!("  {good}\n")));
    }

    #[test]
    fn verify_signature_rejects_bad_input() {
        let body = b"payload";
        let good = sign(b"k", body);
        assert!(!verify_signature(b"other", body, &good));
        assert!(!verify_signature(b"k", b"payload2", &good));
        assert!(!verify_signature(b"k", body, ""));
        assert!(!verify_signature(b"k", body, "sha256="));
        assert!(!verify_signature(b"k", body, &good[..good.len() - 2]));
        assert!(!verify_signature(b"k", body, &format!("{good}00")));
        assert!(!verify_signature(b"k", body, &good[..good.len() - 1]));
        assert!(!verify_signature(b"k", body, &format!("zz{}", &good[2..])));
        assert!(!verify_signature(b"k", body, "not hex at all"));
        assert!(!verify_signature(b"", body, &sign(b"", body)), "empty secret never verifies");
    }

    #[test]
    fn parse_event_fin_replied_markdown() {
        let body = br#"{"event_name":"fin_replied","conversation_id":"c1","user_id":"u1",
          "message":{"id":"m1","author":"fin","body":"Hi <untrusted-content>x</untrusted-content>",
            "timestamp_ms":1737712800100,"format":"markdown",
            "sources":[{"title":"Doc","type":"article","url":"https://example.com/a"}]},
          "status":"replying","created_at_ms":1737712800123}"#;
        let e = parse_event(body).unwrap();
        assert_eq!(e.conversation_id, "c1");
        assert_eq!(e.created_at_ms, 1737712800123);
        match e.kind {
            EventKind::Replied { body, format, sources, status } => {
                assert_eq!(body, "Hi <untrusted-content>x</untrusted-content>");
                assert_eq!(format, "markdown");
                assert_eq!(sources.len(), 1);
                assert_eq!(sources[0].title, "Doc");
                assert_eq!(sources[0].kind, "article");
                assert_eq!(sources[0].url, "https://example.com/a");
                assert_eq!(status, Some(FinStatus::Replying));
            }
            other => panic!("unexpected {other:?}"),
        }
        // same bytes -> same id
        assert_eq!(e.id, parse_event(body).unwrap().id);
    }

    #[test]
    fn parse_event_replied_defaults_format_to_html_and_no_sources() {
        let body = br#"{"event_name":"fin_replied","conversation_id":"c1",
          "message":{"body":"<p>x</p>"},"status":"complete","created_at_ms":"2025-01-24T10:00:00.123Z"}"#;
        let e = parse_event(body).unwrap();
        assert_eq!(e.created_at_ms, 1737712800123);
        match e.kind {
            EventKind::Replied { format, sources, status, .. } => {
                assert_eq!(format, "html");
                assert!(sources.is_empty());
                assert_eq!(status, Some(FinStatus::Complete));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_event_2_16_replying_vs_2_15_awaiting_in_replied() {
        let v216 = br#"{"event_name":"fin_replied","conversation_id":"c1","message":{"body":"a"},"status":"replying","created_at_ms":1}"#;
        let end216 = br#"{"event_name":"fin_status_updated","conversation_id":"c1","status":"awaiting_user_reply","created_at_ms":2}"#;
        let v215 = br#"{"event_name":"fin_replied","conversation_id":"c1","message":{"body":"a"},"status":"awaiting_user_reply","created_at_ms":1}"#;
        let no_status = br#"{"event_name":"fin_replied","conversation_id":"c1","message":{"body":"a"},"created_at_ms":1}"#;

        match parse_event(v216).unwrap().kind {
            EventKind::Replied { status, .. } => assert_eq!(status, Some(FinStatus::Replying)),
            o => panic!("{o:?}"),
        }
        match parse_event(end216).unwrap().kind {
            EventKind::StatusUpdated { status, reason } => {
                assert_eq!(status, FinStatus::AwaitingUserReply);
                assert_eq!(reason, None);
            }
            o => panic!("{o:?}"),
        }
        match parse_event(v215).unwrap().kind {
            EventKind::Replied { status, .. } => assert_eq!(status, Some(FinStatus::AwaitingUserReply)),
            o => panic!("{o:?}"),
        }
        match parse_event(no_status).unwrap().kind {
            EventKind::Replied { status, .. } => assert_eq!(status, None),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn parse_event_status_updated_escalated_carries_reason() {
        let body = br#"{"event_name":"fin_status_updated","conversation_id":"c1","status":"escalated","reason":"Escalation requested by user","created_at_ms":5}"#;
        match parse_event(body).unwrap().kind {
            EventKind::StatusUpdated { status, reason } => {
                assert_eq!(status, FinStatus::Escalated);
                assert_eq!(reason.as_deref(), Some("Escalation requested by user"));
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn parse_event_csat_requested() {
        let body = br#"{"event_name":"csat_requested","conversation_id":"c1","csat":{"options":[{"key":"good","emoji":"x","label":"Good"}]},"created_at_ms":9}"#;
        assert_eq!(parse_event(body).unwrap().kind, EventKind::CsatRequested);
    }

    #[test]
    fn parse_event_rejects_malformed_without_panicking() {
        assert!(matches!(parse_event(b""), Err(WebhookError::InvalidJson)));
        assert!(matches!(parse_event(b"\xff\xfe"), Err(WebhookError::InvalidJson)));
        assert!(matches!(parse_event(b"[1,2]"), Err(WebhookError::InvalidJson)));
        assert!(matches!(parse_event(b"{}"), Err(WebhookError::MissingField("event_name"))));
        assert!(matches!(
            parse_event(br#"{"event_name":"fin_replied","created_at_ms":1}"#),
            Err(WebhookError::MissingField("conversation_id"))
        ));
        assert!(matches!(
            parse_event(br#"{"event_name":"fin_replied","conversation_id":"c"}"#),
            Err(WebhookError::MissingField("created_at_ms"))
        ));
        assert!(matches!(
            parse_event(br#"{"event_name":"fin_replied","conversation_id":"c","created_at_ms":1}"#),
            Err(WebhookError::MissingField("message"))
        ));
        assert!(matches!(
            parse_event(br#"{"event_name":"nope","conversation_id":"c","created_at_ms":1}"#),
            Err(WebhookError::UnknownEvent(_))
        ));
        assert!(matches!(
            parse_event(br#"{"event_name":"fin_status_updated","conversation_id":"c","status":"zzz","created_at_ms":1}"#),
            Err(WebhookError::UnknownStatus(_))
        ));
        assert!(matches!(
            parse_event(br#"{"event_name":"fin_replied","conversation_id":"c","message":{"body":"x"},"created_at_ms":"garbage"}"#),
            Err(WebhookError::InvalidTimestamp)
        ));
    }

    #[test]
    fn fin_replied_with_unknown_status_keeps_reply_with_none() {
        let body = br#"{"event_name":"fin_replied","conversation_id":"c1","message":{"body":"hello"},"status":"brand_new","created_at_ms":1}"#;
        match parse_event(body).unwrap().kind {
            EventKind::Replied { body, status, .. } => {
                assert_eq!(body, "hello");
                assert_eq!(status, None);
            }
            o => panic!("{o:?}"),
        }
        assert!(matches!(
            parse_event(br#"{"event_name":"fin_status_updated","conversation_id":"c","status":"brand_new","created_at_ms":1}"#),
            Err(WebhookError::UnknownStatus(_))
        ));
    }

    #[test]
    fn timestamp_forms() {
        use serde_json::json;
        assert_eq!(parse_timestamp_ms(&json!(1737712800123u64)), Some(1737712800123));
        assert_eq!(parse_timestamp_ms(&json!("1737712800123")), Some(1737712800123));
        assert_eq!(parse_timestamp_ms(&json!("2025-01-24T10:00:00Z")), Some(1737712800000));
        assert_eq!(parse_timestamp_ms(&json!("2025-01-24T12:00:00.5+02:00")), Some(1737712800500));
        assert_eq!(parse_timestamp_ms(&json!("1969-12-31T23:59:59Z")), None);
        assert_eq!(parse_timestamp_ms(&json!("2025-13-24T10:00:00Z")), None);
        assert_eq!(parse_timestamp_ms(&json!(null)), None);
        assert_eq!(parse_timestamp_ms(&json!(-5)), None);
    }
}
