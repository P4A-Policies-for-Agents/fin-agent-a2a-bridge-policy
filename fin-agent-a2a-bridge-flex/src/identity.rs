// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Caller identity: resolves the Fin `user.id` from the request.
//!
//! `userIdExpr` is a plain string property (not `format: dataweave`), so the gateway does
//! not evaluate it. The policy supports the header-selector subset of the expression
//! language, which covers the documented default:
//!
//! - `attributes.headers['x-user-id']` / `attributes.headers["x-user-id"]`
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
            "userIdExpr '{e}' is not supported: use attributes.headers['<header-name>']"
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

/// The caller's user id, or `None` when the selected header is absent, blank, too long or
/// contains control characters. `header` looks up a request header by lower-case name.
pub fn resolve_user(settings: &Settings, header: impl Fn(&str) -> Option<String>) -> Option<String> {
    let name = header_name(&settings.user_id_expr).ok()?;
    let value = header(&name)?;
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

    #[test]
    fn unsupported_expressions_rejected() {
        for e in ["", "payload.user", "attributes.headers", "attributes.headers['']", "attributes.headers['a b']", "vars.x"] {
            assert!(header_name(e).is_err(), "{e}");
        }
    }
}
