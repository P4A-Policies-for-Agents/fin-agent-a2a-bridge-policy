// Copyright 2026 Salesforce, Inc. All rights reserved.
//! A2A-Version header and query negotiation (v1.0 only).

/// Header name carrying the negotiated A2A version.
pub const VERSION_HEADER: &str = "A2A-Version";
/// The only supported protocol version.
pub const SUPPORTED: &str = "1.0";

/// True when the request negotiates A2A v1.0 via the `A2A-Version` header or the
/// `A2A-Version` query parameter (key matched case-insensitively). `query` may carry a
/// leading `?`.
pub fn is_v1(header: Option<&str>, query: &str) -> bool {
    if header.is_some_and(|v| v.trim() == SUPPORTED) {
        return true;
    }
    query
        .trim_start_matches('?')
        .split('&')
        .any(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            k.eq_ignore_ascii_case(VERSION_HEADER) && v == SUPPORTED
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_1_0_accepted() {
        assert!(is_v1(Some("1.0"), ""));
        assert!(is_v1(Some(" 1.0 "), ""));
    }

    #[test]
    fn query_1_0_accepted_case_insensitive_key() {
        assert!(is_v1(None, "a2a-version=1.0"));
        assert!(is_v1(None, "x=1&A2A-Version=1.0"));
        assert!(is_v1(None, "?A2A-Version=1.0"));
    }

    #[test]
    fn missing_or_other_versions_rejected() {
        assert!(!is_v1(None, ""));
        assert!(!is_v1(Some("0.3"), ""));
        assert!(!is_v1(Some("1.0.1"), "A2A-Version=0.3"));
        assert!(!is_v1(None, "A2A-Version=1.00"));
    }
}
