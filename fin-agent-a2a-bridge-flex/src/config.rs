// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Validated view of the generated policy [`Config`].
//!
//! The generated struct carries every optional property as `Option`; defaults and
//! range checks live here so the rest of the policy never sees an unvalidated value.

use crate::generated::config::Config;
use std::fmt;

pub const DEFAULT_INTERCOM_VERSION: &str = "2.18";
pub const MIN_INTERCOM_VERSION: (u32, u32) = (2, 14);
pub const DEFAULT_WEBHOOK_PATH: &str = "/fin/webhook";
pub const DEFAULT_TASK_TTL_MS: u64 = 86_400_000;
pub const DEFAULT_MAX_BLOCK_MS: u64 = 30_000;
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 500;
pub const DEFAULT_CARD_TTL_MS: u64 = 300_000;
const DEFAULT_USER_ID_EXPR: &str = "authentication.principal";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Conversation,
    StatelessAsk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscalatedState {
    InputRequired,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamingMode {
    Buffered,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    pub access_token: String,
    pub region: String,
    pub host: String,
    pub intercom_version: String,
    pub webhook_secret: String,
    pub webhook_path: String,
    /// `response_format` sent to Fin; `None` omits the field so Fin uses its default
    /// (markdown and html can be plan-restricted on the Fin side).
    pub response_format: Option<String>,
    pub mode: Mode,
    pub escalated_state: EscalatedState,
    pub user_id_expr: String,
    /// `user_id_expr` parsed once at configuration time.
    pub user_source: crate::identity::Source,
    pub discovery_user_id: Option<String>,
    pub task_ttl_ms: u64,
    pub max_block_ms: u64,
    pub poll_interval_ms: u64,
    pub push_allowed_hosts: Vec<String>,
    pub max_new_conv_per_user_hour: u32,
    pub card_ttl_ms: u64,
    pub streaming_mode: StreamingMode,
}

// Manual Debug so the two secrets can never reach a log line.
impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("access_token", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .field("region", &self.region)
            .field("host", &self.host)
            .field("intercom_version", &self.intercom_version)
            .field("webhook_path", &self.webhook_path)
            .field("mode", &self.mode)
            .field("streaming_mode", &self.streaming_mode)
            .finish_non_exhaustive()
    }
}

fn host_for_region(region: &str) -> Option<&'static str> {
    match region {
        "us" => Some("api.intercom.io"),
        "eu" => Some("api.eu.intercom.io"),
        "au" => Some("api.au.intercom.io"),
        _ => None,
    }
}

fn parse_version(v: &str) -> Result<(u32, u32), String> {
    let mut parts = v.split('.');
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let minor = parts.next().and_then(|p| p.parse::<u32>().ok());
    match (major, minor, parts.next()) {
        (Some(a), Some(b), None) => Ok((a, b)),
        _ => Err(format!("intercomVersion '{v}' is not of the form <major>.<minor>")),
    }
}

fn positive(name: &str, value: Option<i64>, default: u64) -> Result<u64, String> {
    match value {
        None => Ok(default),
        Some(v) if v >= 1 => Ok(v as u64),
        Some(v) => Err(format!("{name} must be >= 1, got {v}")),
    }
}

impl Settings {
    pub fn from_config(config: &Config) -> Result<Settings, String> {
        let access_token = config.access_token.trim().to_string();
        if access_token.is_empty() {
            return Err("accessToken must not be empty".to_string());
        }
        let webhook_secret = config.webhook_secret.trim().to_string();
        if webhook_secret.is_empty() {
            return Err("webhookSecret must not be empty".to_string());
        }

        let region = config.region.clone().unwrap_or_else(|| "us".to_string());
        let host = host_for_region(&region)
            .ok_or_else(|| format!("unknown region '{region}' (expected us, eu or au)"))?
            .to_string();

        let intercom_version = config
            .intercom_version
            .clone()
            .unwrap_or_else(|| DEFAULT_INTERCOM_VERSION.to_string());
        if parse_version(&intercom_version)? < MIN_INTERCOM_VERSION {
            return Err(format!(
                "intercomVersion {intercom_version} is below the minimum {}.{}",
                MIN_INTERCOM_VERSION.0, MIN_INTERCOM_VERSION.1
            ));
        }

        let webhook_path = config
            .webhook_path
            .clone()
            .unwrap_or_else(|| DEFAULT_WEBHOOK_PATH.to_string());
        if !webhook_path.starts_with('/') {
            return Err("webhookPath must start with '/'".to_string());
        }

        let response_format = match config.response_format.as_deref() {
            None => None,
            Some(f @ ("markdown" | "html")) => Some(f.to_string()),
            Some(o) => return Err(format!("unknown responseFormat '{o}' (expected html or markdown)")),
        };
        let mode = match config.mode.as_deref() {
            None | Some("conversation") => Mode::Conversation,
            Some("stateless-ask") => Mode::StatelessAsk,
            Some(o) => return Err(format!("unknown mode '{o}'")),
        };
        let escalated_state = match config.escalated_state.as_deref() {
            None | Some("input-required") => EscalatedState::InputRequired,
            Some("failed") => EscalatedState::Failed,
            Some(o) => return Err(format!("unknown escalatedState '{o}'")),
        };
        // Buffered is the only mode: spike S5 failed for relay.
        let streaming_mode = match config.streaming_mode.as_deref() {
            None | Some("buffered") => StreamingMode::Buffered,
            Some("relay") => {
                return Err("streamingMode 'relay' is not supported: spike S5 failed (docs/agent-notes/2026-12-13-s5-streaming.md)".into())
            }
            Some(o) => return Err(format!("unknown streamingMode '{o}'")),
        };

        let task_ttl_ms = positive("taskTtlMs", config.task_ttl_ms, DEFAULT_TASK_TTL_MS)?;
        // The remote store takes the TTL as u32 milliseconds.
        if task_ttl_ms > u64::from(u32::MAX) {
            return Err(format!("taskTtlMs must be <= {}", u32::MAX));
        }
        let max_block_ms = positive("maxBlockMs", config.max_block_ms, DEFAULT_MAX_BLOCK_MS)?;
        let poll_interval_ms =
            positive("pollIntervalMs", config.poll_interval_ms, DEFAULT_POLL_INTERVAL_MS)?;
        if poll_interval_ms > max_block_ms {
            return Err("pollIntervalMs must not exceed maxBlockMs".to_string());
        }
        let card_ttl_ms = positive("cardTtlMs", config.card_ttl_ms, DEFAULT_CARD_TTL_MS)?;
        let max_new_conv_per_user_hour = match config.max_new_conv_per_user_hour {
            None => 0,
            Some(v) if (0..=i64::from(u32::MAX)).contains(&v) => v as u32,
            Some(v) => return Err(format!("maxNewConvPerUserHour out of range: {v}")),
        };

        // Each entry becomes a registered push service, so it must pass the same SSRF guard
        // as a push URL. Errors name the index only.
        let mut push_allowed_hosts = config
            .push_allowed_hosts
            .iter()
            .flatten()
            .map(|h| h.trim())
            .enumerate()
            .filter(|(_, h)| !h.is_empty())
            .map(|(i, h)| {
                crate::ssrf::allow_entry_key(h)
                    .map_err(|e| format!("pushAllowedHosts[{i}] is invalid: {}", e.message().replace("push notification url ", "")))
            })
            .collect::<Result<Vec<String>, _>>()?;
        // One registered service per authority: `host` and `host:443` are the same entry.
        let mut seen = Vec::with_capacity(push_allowed_hosts.len());
        push_allowed_hosts.retain(|h| if seen.contains(h) { false } else { seen.push(h.clone()); true });

        let user_id_expr = config
            .user_id_expr
            .clone()
            .unwrap_or_else(|| DEFAULT_USER_ID_EXPR.to_string());
        let user_source = crate::identity::source(&user_id_expr)?;

        Ok(Settings {
            access_token,
            region,
            host,
            intercom_version,
            webhook_secret,
            webhook_path,
            response_format,
            mode,
            escalated_state,
            user_id_expr,
            user_source,
            discovery_user_id: config
                .discovery_user_id
                .clone()
                .filter(|s| !s.trim().is_empty()),
            task_ttl_ms,
            max_block_ms,
            poll_interval_ms,
            push_allowed_hosts,
            max_new_conv_per_user_hour,
            card_ttl_ms,
            streaming_mode,
        })
    }

    /// Base URL of the regional Intercom API. Both the Flex `init` (service registration)
    /// and `configure` (request `Service`) derive the Fin service from this one value, so
    /// the cluster name they compute from its authority always matches.
    pub fn fin_base_url(&self) -> String {
        format!("https://{}", self.host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(extra: &str) -> Config {
        let json = format!(r#"{{"accessToken":"AT-xyz-1","webhookSecret":"WS-xyz-2"{extra}}}"#);
        serde_json::from_str(&json).expect("test config parses")
    }

    #[test]
    fn secrets_are_trimmed() {
        let json = r#"{"accessToken":" AT\n","webhookSecret":"  WS-xyz-2\n"}"#;
        let s = Settings::from_config(&serde_json::from_str(json).expect("parses")).expect("valid");
        assert_eq!(s.access_token, "AT");
        assert_eq!(s.webhook_secret, "WS-xyz-2");
        let blank = r#"{"accessToken":"AT","webhookSecret":" \n"}"#;
        assert!(Settings::from_config(&serde_json::from_str(blank).expect("parses")).is_err());
    }

    #[test]
    fn invalid_user_id_expr_fails_at_configure() {
        assert!(Settings::from_config(&cfg(r#","userIdExpr":"payload.user""#)).is_err());
    }

    #[test]
    fn push_allowed_hosts_validated_and_normalized() {
        let s = Settings::from_config(&cfg(r#","pushAllowedHosts":[" Hooks.Example.com ","alt.example.com:8443","x.example.com:443","","hooks.example.com:443"]"#))
            .expect("valid hosts");
        assert_eq!(s.push_allowed_hosts, vec!["hooks.example.com", "alt.example.com:8443", "x.example.com"]);
        for bad in ["localhost", "127.0.0.1", "10.0.0.1", "https://hooks.example.com", "hooks.example.com/a", "user@hooks.example.com", "single"] {
            let err = Settings::from_config(&cfg(&format!(r#","pushAllowedHosts":["ok.example.com","{bad}"]"#))).unwrap_err();
            assert!(err.contains("pushAllowedHosts[1]"), "{bad}: {err}");
            assert!(!err.contains(bad), "the value is not echoed: {err}");
        }
    }

    #[test]
    fn rejects_intercom_version_below_2_14() {
        let err = Settings::from_config(&cfg(r#","intercomVersion":"2.13""#)).unwrap_err();
        assert!(err.contains("2.13"), "{err}");
        assert!(Settings::from_config(&cfg(r#","intercomVersion":"2.14""#)).is_ok());
        assert!(Settings::from_config(&cfg(r#","intercomVersion":"2.16""#)).is_ok());
        assert!(Settings::from_config(&cfg(r#","intercomVersion":"abc""#)).is_err());
    }

    #[test]
    fn rejects_unknown_region() {
        let err = Settings::from_config(&cfg(r#","region":"mars""#)).unwrap_err();
        assert!(err.contains("mars"), "{err}");
    }

    #[test]
    fn region_selects_host() {
        let s = Settings::from_config(&cfg(r#","region":"eu""#)).unwrap();
        assert_eq!(s.host, "api.eu.intercom.io");
    }

    #[test]
    fn defaults_applied() {
        let s = Settings::from_config(&cfg("")).unwrap();
        assert_eq!(s.intercom_version, "2.18");
        assert_eq!(s.escalated_state, EscalatedState::InputRequired);
        assert_eq!(s.max_block_ms, 30_000);
        assert_eq!(s.poll_interval_ms, 500);
        assert_eq!(s.webhook_path, "/fin/webhook");
        assert_eq!(s.card_ttl_ms, 300_000);
        assert_eq!(s.streaming_mode, StreamingMode::Buffered);
        assert_eq!(s.mode, Mode::Conversation);
        assert_eq!(s.region, "us");
        assert_eq!(s.host, "api.intercom.io");
        assert_eq!(s.response_format, None, "unset responseFormat leaves Fin's default");
    }

    #[test]
    fn response_format_validated() {
        let fmt = |v: &str| Settings::from_config(&cfg(&format!(r#","responseFormat":"{v}""#))).map(|s| s.response_format);
        assert_eq!(fmt("html"), Ok(Some("html".to_string())));
        assert_eq!(fmt("markdown"), Ok(Some("markdown".to_string())));
        assert!(fmt("text").is_err());
        assert!(fmt("").is_err());
    }

    #[test]
    fn debug_redacts_secrets() {
        let s = Settings::from_config(&cfg("")).unwrap();
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("AT-xyz-1") && !dbg.contains("WS-xyz-2"), "{dbg}");
    }

    #[test]
    fn relay_mode_is_rejected() {
        let err = Settings::from_config(&cfg(r#","streamingMode":"relay""#)).unwrap_err();
        assert!(err.contains("s5-streaming"), "{err}");
        assert!(Settings::from_config(&cfg(r#","streamingMode":"buffered""#)).is_ok());
    }

    #[test]
    fn rejects_poll_interval_above_max_block() {
        assert!(Settings::from_config(&cfg(r#","pollIntervalMs":5000,"maxBlockMs":1000"#)).is_err());
    }
}
