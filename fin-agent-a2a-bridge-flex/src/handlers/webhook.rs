// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Fin webhook ingestion: verify the signature, store the event, acknowledge.
//!
//! Order matters: size cap, then signature, then parse, then write. Nothing is written for
//! an unsigned or malformed request, and error bodies carry fixed text only (no signature,
//! secret, conversation id or upstream data). Push fan-out is not done here.

use pdk::data_storage::DataStorage;
use pdk::logger;

use crate::a2a::error::Rendered;
use crate::config::Settings;
use crate::fin::webhook::{parse_event, verify_signature, WebhookError};
use crate::store::Store;

/// Largest webhook body accepted; larger bodies are rejected before any HMAC work.
pub const MAX_WEBHOOK_BODY_BYTES: usize = 1 << 20;

fn reply(status: u32, body: &str) -> Rendered {
    Rendered { status, content_type: "application/json", body: body.to_string() }
}

/// 413 for a declared or actual body over [`MAX_WEBHOOK_BODY_BYTES`].
pub fn payload_too_large() -> Rendered {
    reply(413, r#"{"error":"payload too large"}"#)
}

fn ack() -> Rendered {
    reply(200, r#"{"ok":true}"#)
}

/// Handles one `POST <webhookPath>`. `sig` is the raw signature header value.
pub async fn handle<S: DataStorage>(
    settings: &Settings,
    store: &Store<'_, S>,
    body: &[u8],
    sig: Option<&str>,
) -> Rendered {
    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return payload_too_large();
    }
    if body.is_empty() {
        return reply(400, r#"{"error":"empty body"}"#);
    }
    let verified = sig.is_some_and(|s| verify_signature(settings.webhook_secret.as_bytes(), body, s));
    if !verified {
        return reply(401, r#"{"error":"invalid signature"}"#);
    }
    let event = match parse_event(body) {
        Ok(e) => e,
        // Signed but not one of ours: acknowledge so Fin does not retry, store nothing.
        Err(WebhookError::UnknownEvent(_)) => return ack(),
        Err(_) => return reply(400, r#"{"error":"invalid webhook payload"}"#),
    };
    // Append first (idempotent on the event id), then mark: a failed append stays
    // retryable because Fin's redelivery is not short-circuited by an early marker.
    if let Err(e) = store.append_event(&event).await {
        logger::warn!("[fin-agent-a2a-bridge] webhook event not stored: {e}");
        return reply(500, r#"{"error":"temporarily unavailable"}"#);
    }
    match store.mark_seen(&event.id).await {
        // TODO(Task 10): fan out push notifications when this is the first sighting.
        Ok(_first_seen) => {}
        Err(e) => logger::warn!("[fin-agent-a2a-bridge] webhook dedupe marker not written: {e}"),
    }
    ack()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fin::model::EventKind;
    use crate::generated::config::Config;
    use crate::store::testutil::{block_on, FakeStorage};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    const SECRET: &str = "test-webhook-secret";

    fn settings() -> Settings {
        let json = format!(r#"{{"accessToken":"AT","webhookSecret":"{SECRET}"}}"#);
        let c: Config = serde_json::from_str(&json).expect("config");
        Settings::from_config(&c).expect("settings")
    }

    fn sign(body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).expect("key");
        mac.update(body);
        mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn run(fake: &FakeStorage, body: &[u8], sig: Option<&str>) -> Rendered {
        let store = Store::new(fake, "a");
        block_on(handle(&settings(), &store, body, sig))
    }

    fn signed(fake: &FakeStorage, body: &[u8]) -> Rendered {
        run(fake, body, Some(&sign(body)))
    }

    const REPLIED: &[u8] = br#"{"event_name":"fin_replied","conversation_id":"c1","message":{"body":"hi"},"status":"replying","created_at_ms":100}"#;

    #[test]
    fn valid_signature_appends_event_and_200() {
        let fake = FakeStorage::default();
        let r = signed(&fake, REPLIED);
        assert_eq!((r.status, r.body.as_str()), (200, r#"{"ok":true}"#));
        let store = Store::new(&fake, "a");
        let evs = block_on(store.load_events("c1"));
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0].kind, EventKind::Replied { .. }));
        // The `sha256=` prefixed form is accepted too.
        let r = run(&fake, REPLIED, Some(&format!("sha256={}", sign(REPLIED))));
        assert_eq!(r.status, 200);
    }

    #[test]
    fn invalid_or_missing_signature_401_no_write() {
        let fake = FakeStorage::default();
        for sig in [None, Some(""), Some("deadbeef"), Some("not hex")] {
            let r = run(&fake, REPLIED, sig);
            assert_eq!(r.status, 401, "{sig:?}");
            assert!(!r.body.contains("deadbeef") && !r.body.contains(SECRET));
        }
        assert_eq!(fake.attempts.get(), 0, "no store call at all");
        // Signed with the wrong secret.
        let mut mac = Hmac::<Sha256>::new_from_slice(b"other").expect("key");
        mac.update(REPLIED);
        let wrong: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(run(&fake, REPLIED, Some(&wrong)).status, 401);
        assert_eq!(fake.attempts.get(), 0);
    }

    #[test]
    fn duplicate_delivery_single_event() {
        let fake = FakeStorage::default();
        assert_eq!(signed(&fake, REPLIED).status, 200);
        let writes_after_first = fake.writes.borrow().len();
        assert_eq!(signed(&fake, REPLIED).status, 200);
        assert_eq!(fake.writes.borrow().len(), writes_after_first, "redelivery writes nothing");
        let store = Store::new(&fake, "a");
        assert_eq!(block_on(store.load_events("c1")).len(), 1);
        assert_eq!(fake.writes.borrow().iter().filter(|k| k.contains(":seen:")).count(), 1);
    }

    #[test]
    fn oversize_body_413() {
        let fake = FakeStorage::default();
        let big = vec![b'x'; MAX_WEBHOOK_BODY_BYTES + 1];
        let r = run(&fake, &big, Some(&sign(&big)));
        assert_eq!(r.status, 413);
        assert_eq!(fake.attempts.get(), 0);
        // Over the cap is rejected even with a bad signature (no HMAC work first).
        assert_eq!(run(&fake, &big, None).status, 413);
    }

    #[test]
    fn event_for_unknown_conversation_is_stored() {
        let fake = FakeStorage::default();
        let body = br#"{"event_name":"fin_status_updated","conversation_id":"never-seen","status":"complete","created_at_ms":5}"#;
        assert_eq!(signed(&fake, body).status, 200);
        let store = Store::new(&fake, "a");
        assert!(block_on(store.load_header("never-seen")).is_none());
        assert_eq!(block_on(store.load_events("never-seen")).len(), 1);
    }

    #[test]
    fn csat_requested_recorded_not_mapped() {
        let fake = FakeStorage::default();
        let body = br#"{"event_name":"csat_requested","conversation_id":"c9","csat":{"options":[]},"created_at_ms":9}"#;
        assert_eq!(signed(&fake, body).status, 200);
        let store = Store::new(&fake, "a");
        let evs = block_on(store.load_events("c9"));
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind, EventKind::CsatRequested);
        let header = crate::store::TaskHeader {
            task_id: "c9".into(),
            user_id: "u".into(),
            created_at_ms: 1,
            mode: crate::config::Mode::Conversation,
        };
        let esc = crate::config::EscalatedState::InputRequired;
        assert_eq!(
            crate::fold::task(&header, &evs, esc).status.state,
            crate::fold::task(&header, &[], esc).status.state,
            "csat is not mapped to a task state"
        );
    }

    #[test]
    fn unparsable_json_400_no_write() {
        let fake = FakeStorage::default();
        for body in [&b"not json"[..], b"[1]", br#"{"event_name":"fin_replied"}"#] {
            let r = signed(&fake, body);
            assert_eq!(r.status, 400);
            assert!(!r.body.contains("fin_replied"));
        }
        assert_eq!(fake.attempts.get(), 0);
    }

    #[test]
    fn unknown_event_name_acked_and_ignored() {
        let fake = FakeStorage::default();
        let body = br#"{"event_name":"something_new","conversation_id":"c1","created_at_ms":1}"#;
        let r = signed(&fake, body);
        assert_eq!((r.status, r.body.as_str()), (200, r#"{"ok":true}"#));
        assert_eq!(fake.attempts.get(), 0);
    }

    #[test]
    fn empty_body_400() {
        let fake = FakeStorage::default();
        assert_eq!(run(&fake, b"", Some(&sign(b""))).status, 400);
        assert_eq!(run(&fake, b"", None).status, 400);
        assert_eq!(fake.attempts.get(), 0);
    }
}
