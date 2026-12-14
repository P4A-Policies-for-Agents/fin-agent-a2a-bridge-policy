// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Caller identity: resolves the Fin `user.id` from the request.
//!
//! `userIdExpr` is a plain string property (not `format: dataweave`), so the gateway does
//! not evaluate it. The policy supports a small subset of the expression language:
//!
//! - `authentication.principal` (default): the principal set by an upstream authentication
//!   policy. A client cannot write it.
//! - `attributes.headers['x-user-id']` (explicit opt-in; client-controlled unless a trusted
//!   upstream policy overwrites it) / `attributes.headers["x-user-id"]`
//! - `attributes.headers.x_user_id` (dot form, for names that are plain identifiers)
//! - any of the above wrapped as `#[ ... ]`
//!
//! Anything else is rejected at configuration time.

use crate::config::Settings;

/// Longest identity accepted; it becomes part of storage keys and the Fin `user.id`.
pub const MAX_USER_ID_LEN: usize = 256;

/// Lower-cased header name selected by `expr`, or an error naming the unsupported form.
pub fn header_name(expr: &str) -> Result<String, String> {
    let e = expr.trim();
    let e = e
        .strip_prefix("#[")
        .and_then(|r| r.strip_suffix(']'))
        .map(str::trim)
        .unwrap_or(e);
    let unsupported = || {
        format!(
            "userIdExpr '{e}' is not supported: use authentication.principal or attributes.headers['<header-name>']"
        )
    };
    let rest = e.strip_prefix("attributes.headers").ok_or_else(unsupported)?;
    let name = if let Some(dot) = rest.strip_prefix('.') {
        dot
    } else {
        let inner = rest
            .strip_prefix('[')
            .and_then(|r| r.strip_suffix(']'))
            .ok_or_else(unsupported)?
            .trim();
        inner
            .strip_prefix('\'')
            .and_then(|r| r.strip_suffix('\''))
            .or_else(|| inner.strip_prefix('"').and_then(|r| r.strip_suffix('"')))
            .ok_or_else(unsupported)?
    };
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(name.to_ascii_lowercase())
    } else {
        Err(unsupported())
    }
}

/// Where the caller id comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The principal set by an upstream authentication policy; clients cannot write it.
    Principal,
    /// A request header (lower-cased name). Opt-in: the client controls it unless a trusted
    /// upstream policy overwrites it.
    Header(String),
}

/// Parses `userIdExpr` into its source, or an error naming the unsupported form.
pub fn source(expr: &str) -> Result<Source, String> {
    let e = expr.trim();
    let inner = e
        .strip_prefix("#[")
        .and_then(|r| r.strip_suffix(']'))
        .map(str::trim)
        .unwrap_or(e);
    if inner == "authentication.principal" {
        return Ok(Source::Principal);
    }
    header_name(e).map(Source::Header)
}

/// The caller's user id, or `None` when the selected source yields nothing, or a blank, too
/// long or control-character value. There is no fallback between sources: with the default
/// (`authentication.principal`) a client-supplied header is never consulted.
/// The source was parsed once at configuration time (`Settings::user_source`).
/// `header` returns every instance of a request header by lower-case name; `principal` is
/// the authentication principal set by an upstream policy. The header form needs exactly
/// one instance: if the trusted front policy appended instead of overwriting, the client's
/// own instance is still present, so a duplicate is treated as a missing identity.
pub fn resolve_user(
    settings: &Settings,
    header: impl Fn(&str) -> Vec<String>,
    principal: Option<String>,
) -> Option<String> {
    let value = match &settings.user_source {
        Source::Principal => principal?,
        Source::Header(name) => {
            let mut values = header(name);
            if values.len() != 1 {
                return None;
            }
            values.pop()?
        }
    };
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_USER_ID_LEN || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_expression_forms() {
        for e in [
            "attributes.headers['x-user-id']",
            "attributes.headers[\"X-User-Id\"]",
            "#[attributes.headers['x-user-id']]",
            " attributes.headers[ 'x-user-id' ] ",
        ] {
            assert_eq!(header_name(e).unwrap(), "x-user-id", "{e}");
        }
        assert_eq!(header_name("attributes.headers.client_id").unwrap(), "client_id");
    }

    fn settings(expr: &str) -> Settings {
        let mut c = serde_json::json!({"accessToken": "t", "webhookSecret": "w"});
        if !expr.is_empty() {
            c["userIdExpr"] = expr.into();
        }
        let config: crate::generated::config::Config = serde_json::from_value(c).expect("config");
        Settings::from_config(&config).expect("settings")
    }

    fn spoofed(name: &str) -> Vec<String> {
        if name == "x-user-id" { vec!["mallory".to_string()] } else { Vec::new() }
    }

    #[test]
    fn authentication_expression_parses() {
        for e in ["authentication.principal", " authentication.principal ", "#[authentication.principal]"] {
            assert_eq!(source(e).unwrap(), Source::Principal, "{e}");
        }
        assert_eq!(source("attributes.headers['x-user-id']").unwrap(), Source::Header("x-user-id".into()));
        assert!(source("authentication.client_id").is_err());
    }

    #[test]
    fn default_source_is_authentication_principal() {
        let s = settings("");
        assert_eq!(s.user_source, Source::Principal);
        assert_eq!(resolve_user(&s, spoofed, Some("alice".into())).as_deref(), Some("alice"));
    }

    #[test]
    fn spoofed_header_without_principal_is_rejected_by_default() {
        assert_eq!(resolve_user(&settings(""), spoofed, None), None);
    }

    #[test]
    fn header_opt_in_still_resolves_from_header() {
        let s = settings("attributes.headers['x-user-id']");
        assert_eq!(resolve_user(&s, spoofed, None).as_deref(), Some("mallory"));
        // The principal is not a fallback for the header form either.
        assert_eq!(resolve_user(&s, |_| Vec::new(), Some("alice".into())), None);
    }

    #[test]
    fn duplicate_header_instances_are_rejected() {
        let s = settings("attributes.headers['x-user-id']");
        let twice = |_: &str| vec!["mallory".to_string(), "alice".to_string()];
        assert_eq!(resolve_user(&s, twice, None), None);
        // Exactly one instance still resolves.
        assert_eq!(resolve_user(&s, spoofed, None).as_deref(), Some("mallory"));
    }

    #[test]
    fn source_is_parsed_once_into_settings() {
        assert_eq!(settings("").user_source, Source::Principal);
        assert_eq!(
            settings("#[attributes.headers['X-User-Id']]").user_source,
            Source::Header("x-user-id".into())
        );
    }

    #[test]
    fn blank_or_oversize_principal_rejected() {
        let s = settings("");
        for p in [String::new(), "   ".into(), "a".repeat(MAX_USER_ID_LEN + 1), "al\nice".into()] {
            assert_eq!(resolve_user(&s, spoofed, Some(p.clone())), None, "{p:?}");
        }
    }

    #[test]
    fn unsupported_expressions_rejected() {
        for e in ["", "payload.user", "attributes.headers", "attributes.headers['']", "attributes.headers['a b']", "vars.x"] {
            assert!(header_name(e).is_err(), "{e}");
        }
    }
}
