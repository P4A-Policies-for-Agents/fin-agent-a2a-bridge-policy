// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Shared harness for the integration tests: one Flex (local mode) running the built policy,
//! one httpmock standing in for Fin, the push receiver and the API backend.
//!
//! Topology (one Docker network, created by pdk-test):
//!
//! ```text
//!  test ──http──▶ api.intercom.io:8081  (Flex, A2A API with the policy, upstream mock:5000/backend/)
//!                 api.intercom.io:443   (Flex, TLS terminator, upstream mock:5000/)
//!  policy ──https──▶ api.intercom.io:443 ──http──▶ mock:5000/fin/...      (Fin calls)
//!  policy ──https──▶ api.intercom.io:443 ──http──▶ mock:5000/receiver/... (push deliveries)
//! ```
//!
//! The policy derives the Fin host from `region` (always `https://api.intercom.io` for `us`),
//! and pdk-test runs one httpmock per test and speaks plain HTTP only. So the Flex container
//! itself is named `api.intercom.io` and hosts a second API on 443 that terminates TLS with a
//! certificate generated for this run and forwards to the mock. The policy is unchanged: it
//! dials the real Fin authority, which the Docker network resolves to the test Flex.
//! Push deliveries use the same authority (allow-listed), routed under `/receiver/`.
//! Anything the A2A API proxies upstream lands under `/backend/`.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use httpmock::{Mock, MockServer};
use pdk_test::port::Port;
use pdk_test::services::flex::{ApiConfig, Flex, FlexConfig, PolicyConfig};
use pdk_test::services::httpmock::{HttpMock, HttpMockConfig};
use pdk_test::TestComposite;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Built policy (`make build` installs the implementation and definition here).
pub const POLICY_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/wasm32-wasip1/release");
/// `logging.yaml` and the device-specific, gitignored `registration.yaml`.
pub const COMMON_CONFIG_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/config");
/// Output of `make show-policy-ref-name` for version 0.1.x.
pub const POLICY_NAME: &str = "fin-agent-a2a-bridge-policy-flex-v0-1";

pub const FLEX_PORT: Port = 8081;
pub const FIN_HOST: &str = "api.intercom.io";
pub const MOCK_HOST: &str = "mock";
pub const MOCK_PORT: Port = 5000;

/// Fixture secrets: nothing here is a real credential.
pub const ACCESS_TOKEN: &str = "it-fixture-access-token";
pub const WEBHOOK_SECRET: &str = "it-fixture-webhook-secret";

/// Path prefix of everything the A2A API forwards to its upstream.
pub const BACKEND_PREFIX: &str = "/backend/";
/// Path prefix of push deliveries on the mock.
pub const RECEIVER_PREFIX: &str = "/receiver/";

pub struct Harness {
    /// Keeps the containers alive for the test.
    pub composite: TestComposite,
    pub flex_url: String,
    pub mock: MockServer,
    pub http: reqwest::Client,
}

/// Policy configuration: fixture secrets, short waits, and the overrides in `extra`.
pub fn policy_config(extra: Value) -> Value {
    let mut c = json!({
        "accessToken": ACCESS_TOKEN,
        "webhookSecret": WEBHOOK_SECRET,
        "region": "us",
        "maxBlockMs": 20000,
        "pollIntervalMs": 200,
    });
    if let (Some(base), Some(more)) = (c.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    c
}

/// Policy configuration that reads the caller from `x-user-id` (header opt-in).
pub fn header_identity_config(extra: Value) -> Value {
    let mut more = json!({"userIdExpr": "attributes.headers['x-user-id']"});
    if let (Some(base), Some(extra)) = (more.as_object_mut(), extra.as_object()) {
        base.extend(extra.clone());
    }
    policy_config(more)
}

impl Harness {
    pub async fn start(config: Value) -> anyhow::Result<Harness> {
        let mock_config = HttpMockConfig::builder().hostname(MOCK_HOST).port(MOCK_PORT).build();
        let api = ApiConfig::builder()
            .name("fin-a2a")
            .upstream(&mock_config)
            .path(BACKEND_PREFIX)
            .port(FLEX_PORT)
            .policies([PolicyConfig::builder().name(POLICY_NAME).configuration(config).build()])
            .build();
        let tls_dir = write_tls_terminator()?;
        let flex_config = FlexConfig::builder()
            .hostname(FIN_HOST)
            .config_mounts([
                (POLICY_DIR.to_string(), "policy".to_string()),
                (COMMON_CONFIG_DIR.to_string(), "common".to_string()),
                (tls_dir.to_string_lossy().to_string(), "fin-tls".to_string()),
                (tls_dir.join(CA_BUNDLE_FILE).to_string_lossy().to_string(), SYSTEM_CA_BUNDLE_MOUNT.to_string()),
            ])
            .with_api(api)
            .build();
        let composite = TestComposite::builder().with_service(flex_config).with_service(mock_config).build().await?;
        let flex: Flex = composite.service()?;
        let flex_url = flex.external_url(FLEX_PORT).ok_or_else(|| anyhow::anyhow!("flex port not published"))?;
        let handle: HttpMock = composite.service()?;
        let mock = MockServer::connect_async(handle.socket()).await;
        let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
        let h = Harness { composite, flex_url, mock, http };
        h.wait_ready().await?;
        Ok(h)
    }

    /// Flex reports ready before every listener answers; wait until the policy itself answers.
    /// The probe is a JSON-RPC call without `A2A-Version`: the policy rejects it in-band
    /// (-32009) without calling Fin or the backend, so it never counts as backend traffic.
    async fn wait_ready(&self) -> anyhow::Result<()> {
        for _ in 0..60 {
            if let Ok((200, b)) = self.rpc(None, None, "GetTask", json!({"id": "probe"})).await {
                if b["error"]["code"] == -32009 {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        anyhow::bail!("Flex A2A API never became ready")
    }

    /// Catch-all on the API backend. Register it FIRST so it wins any overlap; the gate
    /// asserts it saw zero requests.
    pub async fn backend_sentinel(&self) -> Mock<'_> {
        self.mock
            .mock_async(|when, then| {
                when.path_contains(BACKEND_PREFIX.trim_end_matches('/'));
                then.status(599).body("proxied to the API backend");
            })
            .await
    }

    /// Fin acknowledges `path` (e.g. `/fin/start`) with `thinking`, the conversation id taken
    /// from `conversation_id`. httpmock 0.6 cannot echo, so the id is fixed per mock.
    pub async fn fin_ack(&self, path: &str, conversation_id: &str) -> Mock<'_> {
        let ack = json!({"conversation_id": conversation_id, "status": "thinking"}).to_string();
        let path = path.to_string();
        self.mock
            .mock_async(move |when, then| {
                when.method(httpmock::Method::POST)
                    .path(path)
                    .header("authorization", format!("Bearer {ACCESS_TOKEN}"))
                    .header("intercom-version", "2.18");
                then.status(200).header("content-type", "application/json").body(ack);
            })
            .await
    }

    pub async fn rpc(&self, user: Option<&str>, version: Option<&str>, method: &str, params: Value) -> anyhow::Result<(u16, Value)> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut req = self.http.post(format!("{}/", self.flex_url)).header("content-type", "application/json").body(body.to_string());
        if let Some(v) = version {
            req = req.header("a2a-version", v);
        }
        if let Some(u) = user {
            req = req.header("x-user-id", u);
        }
        let r = req.send().await?;
        let status = r.status().as_u16();
        let text = r.text().await?;
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::String(text))))
    }

    /// HTTP+JSON call. Returns status, content-type and the raw body.
    pub async fn rest_raw(&self, method: &str, path: &str, user: Option<&str>, version: Option<&str>, body: Option<Value>) -> anyhow::Result<(u16, String, String)> {
        let url = format!("{}{}", self.flex_url, path);
        let mut req = match method {
            "POST" => self.http.post(url),
            "DELETE" => self.http.delete(url),
            _ => self.http.get(url),
        };
        if let Some(v) = version {
            req = req.header("a2a-version", v);
        }
        if let Some(u) = user {
            req = req.header("x-user-id", u);
        }
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(b.to_string());
        }
        let r = req.send().await?;
        let status = r.status().as_u16();
        let ct = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        Ok((status, ct, r.text().await?))
    }

    pub async fn rest(&self, method: &str, path: &str, user: Option<&str>, body: Option<Value>) -> anyhow::Result<(u16, Value)> {
        let (status, _, text) = self.rest_raw(method, path, user, Some("1.0"), body).await?;
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::String(text))))
    }

    /// POST a Fin webhook signed with `secret` (or the fixture secret).
    pub async fn webhook(&self, payload: &Value, secret: Option<&str>) -> anyhow::Result<u16> {
        let body = payload.to_string();
        let sig = sign(secret.unwrap_or(WEBHOOK_SECRET), body.as_bytes());
        let r = self
            .http
            .post(format!("{}/fin/webhook", self.flex_url))
            .header("content-type", "application/json")
            .header("x-fin-agent-api-webhook-signature", sig)
            .body(body)
            .send()
            .await?;
        Ok(r.status().as_u16())
    }
}

pub fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// The task (and Fin conversation) id the policy mints for a new task: SHA-256 over the
/// length-prefixed user id and messageId. Mirrors `handlers::send::mint_conversation_id`; the
/// tests also assert the returned id equals it, so a drift fails loudly.
pub fn minted_task_id(user: &str, message_id: &str) -> String {
    let mut h = Sha256::new();
    for part in [user, message_id] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn send_params(message_id: &str, task_id: Option<&str>, return_immediately: bool) -> Value {
    let mut message = json!({"messageId": message_id, "role": "ROLE_USER", "parts": [{"text": "Where is my order?"}]});
    if let Some(t) = task_id {
        message["taskId"] = json!(t);
    }
    json!({"message": message, "configuration": {"returnImmediately": return_immediately}})
}

pub fn replied(conversation_id: &str, body: &str, status: &str) -> Value {
    json!({
        "event_name": "fin_replied", "conversation_id": conversation_id, "status": status,
        "message": {"body": body, "format": "markdown"}, "created_at_ms": now_ms()
    })
}

pub fn state_of(task: &Value) -> &str {
    task["status"]["state"].as_str().unwrap_or_default()
}

/// The JSON payload of every `data:` frame of an SSE body.
pub fn sse_frames(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter(|f| !f.trim().is_empty())
        .map(|f| {
            let data = f.strip_prefix("data: ").unwrap_or_else(|| panic!("not a data frame: {f}"));
            serde_json::from_str(data).unwrap_or_else(|_| panic!("frame is not JSON: {data}"))
        })
        .collect()
}

/// First key of each payload (`task`, `artifactUpdate`, `statusUpdate`, ...).
pub fn kinds(payloads: &[Value]) -> Vec<String> {
    payloads.iter().map(|p| p.as_object().and_then(|o| o.keys().next().cloned()).unwrap_or_default()).collect()
}

/// Polls `check` every 200 ms until it returns true or `timeout` passes.
pub async fn eventually<F, Fut>(timeout: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

/// The test CA file written next to the terminator GCL.
const CA_BUNDLE_FILE: &str = "test-ca.pem";

/// Mount name that lands the test CA on the system trust bundle of the Flex container
/// (`/etc/ssl/certs/ca-certificates.crt`). pdk-test mounts every entry under
/// `/usr/local/share/mulesoft/flex-gateway/conf.d/<name>` and Docker normalises the path.
///
/// Why: the policy registers its own Fin Service (`https://api.intercom.io:443`) at init, and
/// Flex rebuilds that cluster with the system bundle, ignoring any `tls-outbound` binding on
/// the same Service name (verified on Flex 1.13.0: the binding is "added" but the cluster's
/// `validation_context` stays `/etc/ssl/certs/ca-certificates.crt`). So the only way to make
/// the unmodified policy trust this run's terminator certificate is to make the bundle trust
/// it. Validation stays ON (SAN `api.intercom.io` is checked), and the container makes no
/// other outbound TLS calls.
const SYSTEM_CA_BUNDLE_MOUNT: &str = "../../../../../../etc/ssl/certs/ca-certificates.crt";

static TLS_SEQ: AtomicU32 = AtomicU32::new(0);

/// Writes the GCL of the in-container TLS terminator (an HTTPS API on 443 forwarding to the
/// mock) with a certificate for `api.intercom.io` generated now. Nothing is committed: the
/// key lives under the cargo test temp dir for this run only.
fn write_tls_terminator() -> anyhow::Result<PathBuf> {
    let cert = rcgen::generate_simple_self_signed(vec![FIN_HOST.to_string()])?;
    let indent = |pem: &str| pem.lines().map(|l| format!("        {l}\n")).collect::<String>();
    let gcl = format!(
        r#"---
apiVersion: gateway.mulesoft.com/v1alpha1
kind: ApiInstance
metadata:
  name: fin-tls-terminator
spec:
  address: https://0.0.0.0:443
  services:
    mock:
      address: http://{MOCK_HOST}:{MOCK_PORT}
      routes:
        - config:
            destinationPath: /
---
apiVersion: gateway.mulesoft.com/v1alpha1
kind: PolicyBinding
metadata:
  name: fin-tls-terminator-tls
spec:
  targetRef:
    kind: ApiInstance
    name: fin-tls-terminator
  policyRef:
    name: tls
  config:
    alpn:
      - h2
      - http/1.1
    certificate:
      key: |
{key}      crt: |
{crt}"#,
        key = indent(&cert.key_pair.serialize_pem()),
        crt = indent(&cert.cert.pem()),
    );
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("fin-tls")
        .join(format!("{}-{}", std::process::id(), TLS_SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("fin-tls.yaml"), gcl)?;
    std::fs::write(dir.join(CA_BUNDLE_FILE), cert.cert.pem())?;
    Ok(dir)
}
