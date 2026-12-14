// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Push notification configs (Create/Get/List/Delete) and push delivery.
//!
//! **Delivery is limited to allow-listed hosts.** PDK 1.11 registers outbound services only
//! in the Flex `init` entrypoint (`FlexAbi::service_create`); there is no public API to
//! register a host at request time. So every `pushAllowedHosts` entry is registered as a
//! service in `init`, and Create refuses (InvalidParams) any URL whose host is not on that
//! list. An empty list therefore disables push notifications: all four config methods then
//! answer `PushNotificationNotSupported` (-32003).
//!
//! **Secrets are write-only.** `token` and `authentication.credentials` are stored for
//! delivery but never returned: Get, List and the Create response omit them and keep only
//! `authentication.scheme`, which tells the client that credentials are set.
//!
//! Ownership follows the task: another user's task is `TaskNotFound` for every method, and
//! an unknown config id is `TaskNotFound` too. Delete writes a tombstone (never `delete`)
//! and is idempotent.

use std::time::Duration;

use pdk::data_storage::DataStorage;
use pdk::hl::Service;
use pdk::logger;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{now_ms, ok, owned_header, Reply, MAX_ID_LEN};
use crate::a2a::error::A2aError;
use crate::a2a::route::Call;
use crate::a2a::types::Task;
use crate::config::Settings;
use crate::store::{push as records, Store, TaskHeader};
use crate::{fold, ssrf, Ctx};

/// Live configs a task may hold.
pub const MAX_CONFIGS_PER_TASK: usize = 5;
// Each replica keeps at most 4x the live cap in records (live + tombstones) per task.
const _: () = assert!(records::MAX_RECORDS_PER_REPLICA == 4 * MAX_CONFIGS_PER_TASK);
/// Upper bound on one push POST.
pub const PUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// Header carrying the client's verification token on every push.
pub const NOTIFICATION_TOKEN_HEADER: &str = "X-A2A-Notification-Token";

const MAX_SECRET_LEN: usize = 4096;
const LOG: &str = "[fin-agent-a2a-bridge]";

/// A registered push destination: one `pushAllowedHosts` entry and its gateway service.
pub struct PushTarget {
    /// Normalized allow-list key (`host`, or `host:port` for a non-443 port).
    pub authority: String,
    pub service: Service,
}

/// One service per allow-listed host. `init` registers these and `configure` keeps them,
/// both built from the same URL so the cluster names match.
pub fn targets(settings: &Settings) -> Result<Vec<PushTarget>, String> {
    settings
        .push_allowed_hosts
        .iter()
        .enumerate()
        .map(|(i, authority)| {
            pdk::serde::deserialize_service(Value::String(format!("https://{authority}")))
                .map(|service| PushTarget { authority: authority.clone(), service })
                .map_err(|_| format!("pushAllowedHosts[{i}] is not a valid host"))
        })
        .collect()
}

/// A stored push config, secrets included. Never serialized into a response.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PushConfig {
    pub id: String,
    pub task_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Always `Bearer` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<String>,
}

impl PushConfig {
    /// The A2A `TaskPushNotificationConfig` shown to clients: no token, no credentials.
    fn public_view(&self) -> Value {
        let mut v = json!({"id": self.id, "taskId": self.task_id, "url": self.url});
        if let Some(scheme) = &self.scheme {
            v["authentication"] = json!({"scheme": scheme});
        }
        v
    }

    fn from_record(rec: &records::PushRecord) -> Option<PushConfig> {
        serde_json::from_value(rec.payload.clone()).ok()
    }
}

fn invalid(msg: &str) -> A2aError {
    A2aError::InvalidParams(msg.to_string())
}

fn required<'a>(v: Option<&'a str>, msg: &str) -> Result<&'a str, A2aError> {
    v.filter(|s| !s.is_empty()).ok_or_else(|| invalid(msg))
}

/// Visible ASCII only, so a value can never split or inject a header.
fn header_safe(v: &str) -> bool {
    !v.is_empty() && v.len() <= MAX_SECRET_LEN && v.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

fn generated_id(task_id: &str, url: &str, now_ms: u64) -> String {
    let mut h = Sha256::new();
    for part in [task_id.as_bytes(), url.as_bytes(), &now_ms.to_be_bytes()] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Optional string field: absent or null is `None`; any other non-string is refused.
fn opt_str<'a>(src: &'a Value, key: &str, msg: &str) -> Result<Option<&'a str>, A2aError> {
    match src.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid(msg)),
    }
}

/// Parses and validates a Create request into a config (nothing is stored yet).
/// Every error message is fixed text: none echoes the URL, token or credentials.
fn parse_create(allowed: &[String], task_id: &str, params: &Value, now_ms: u64) -> Result<PushConfig, A2aError> {
    if opt_str(params, "taskId", "taskId must be a string")?.is_some_and(|t| t != task_id) {
        return Err(invalid("taskId does not match the request path"));
    }
    // A2A v1.0 sends the config flat; accept the older nested form as well.
    let src = params.get("pushNotificationConfig").filter(|v| v.is_object()).unwrap_or(params);
    let url = opt_str(src, "url", "url must be a string")?.ok_or_else(|| invalid(ssrf::SsrfError::Empty.message()))?;
    if allowed.is_empty() {
        // No registered push services: nothing can be delivered.
        return Err(invalid(ssrf::SsrfError::NotAllowListed.message()));
    }
    ssrf::validate_push_url(url, allowed).map_err(|e| invalid(e.message()))?;
    let id = match opt_str(src, "id", "id must be a string")? {
        Some(id) if !valid_id(id) => return Err(invalid("id is invalid")),
        Some(id) => id.to_string(),
        None => generated_id(task_id, url, now_ms),
    };
    let token = opt_str(src, "token", "token must be a string")?;
    if token.is_some_and(|t| !header_safe(t)) {
        return Err(invalid("token is invalid"));
    }
    let (scheme, credentials) = match src.get("authentication") {
        None | Some(Value::Null) => (None, None),
        Some(auth) if auth.is_object() => {
            let scheme = opt_str(auth, "scheme", "authentication.scheme must be a string")?;
            if !scheme.is_some_and(|s| s.eq_ignore_ascii_case("bearer")) {
                return Err(invalid("only Bearer push authentication is supported"));
            }
            let creds = opt_str(auth, "credentials", "authentication.credentials must be a string")?;
            match creds {
                Some(c) if header_safe(c) => (Some("Bearer".to_string()), Some(c.to_string())),
                _ => return Err(invalid("authentication.credentials is invalid")),
            }
        }
        Some(_) => return Err(invalid("authentication must be an object")),
    };
    Ok(PushConfig {
        id,
        task_id: task_id.to_string(),
        url: url.to_string(),
        token: token.map(str::to_owned),
        scheme,
        credentials,
    })
}

/// Create (or replace, for an existing id) a config on the caller's task.
pub async fn create_config<S: DataStorage>(
    store: &Store<'_, S>,
    user: &str,
    allowed: &[String],
    task_id: Option<&str>,
    params: &Value,
    now_ms: u64,
) -> Result<Value, A2aError> {
    let task_id = required(task_id, "taskId is required")?;
    owned_header(store, user, task_id).await?;
    let config = parse_create(allowed, task_id, params, now_ms)?;
    let live = records::list(store, task_id).await;
    if live.len() >= MAX_CONFIGS_PER_TASK && !live.iter().any(|r| r.config_id == config.id) {
        return Err(invalid("too many push notification configs for this task"));
    }
    let payload = serde_json::to_value(&config).map_err(|_| A2aError::Internal("internal error".into()))?;
    let stored = records::upsert(store, task_id, &config.id, payload, now_ms).await.map_err(|e| {
        logger::warn!("{LOG} push config not stored: {e}");
        A2aError::Internal("temporarily unavailable".into())
    })?;
    if stored == records::Upserted::NoRoom {
        return Err(invalid("too many push notification records for this task"));
    }
    Ok(config.public_view())
}

pub async fn get_config<S: DataStorage>(
    store: &Store<'_, S>,
    user: &str,
    task_id: Option<&str>,
    config_id: Option<&str>,
) -> Result<Value, A2aError> {
    let task_id = required(task_id, "taskId is required")?;
    let config_id = required(config_id, "id is required")?;
    if config_id.len() > MAX_ID_LEN {
        return Err(invalid("id is too long"));
    }
    owned_header(store, user, task_id).await?;
    records::get(store, task_id, config_id)
        .await
        .as_ref()
        .and_then(PushConfig::from_record)
        .map(|c| c.public_view())
        .ok_or(A2aError::TaskNotFound)
}

/// All live configs of the caller's task. At most [`MAX_CONFIGS_PER_TASK`], so one page.
pub async fn list_configs<S: DataStorage>(
    store: &Store<'_, S>,
    user: &str,
    task_id: Option<&str>,
) -> Result<Value, A2aError> {
    let task_id = required(task_id, "taskId is required")?;
    owned_header(store, user, task_id).await?;
    let configs: Vec<Value> = records::list(store, task_id)
        .await
        .iter()
        .filter_map(PushConfig::from_record)
        .map(|c| c.public_view())
        .collect();
    Ok(json!({"configs": configs, "nextPageToken": ""}))
}

/// Tombstones a config. Idempotent: an unknown or already deleted id also succeeds, and
/// writes nothing.
pub async fn delete_config<S: DataStorage>(
    store: &Store<'_, S>,
    user: &str,
    task_id: Option<&str>,
    config_id: Option<&str>,
    now_ms: u64,
) -> Result<Value, A2aError> {
    let task_id = required(task_id, "taskId is required")?;
    let config_id = required(config_id, "id is required")?;
    if config_id.len() > MAX_ID_LEN {
        return Err(invalid("id is too long"));
    }
    owned_header(store, user, task_id).await?;
    records::tombstone(store, task_id, config_id, now_ms).await.map_err(|e| {
        logger::warn!("{LOG} push config not deleted: {e}");
        A2aError::Internal("temporarily unavailable".into())
    })?;
    Ok(json!({}))
}

/// Push is enabled only when an allow-list of push hosts is configured (the same switch the
/// card's `capabilities.pushNotifications` follows). When it is off, all four config methods
/// answer `PushNotificationNotSupported` (-32003) before any lookup.
fn ensure_enabled(settings: &Settings) -> Result<(), A2aError> {
    if settings.push_allowed_hosts.is_empty() {
        return Err(A2aError::PushNotificationNotSupported);
    }
    Ok(())
}

/// `CreateTaskPushNotificationConfig` / `POST /tasks/{id}/pushNotificationConfigs`.
pub async fn create<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    ensure_enabled(ctx.settings)?;
    let result = create_config(
        ctx.store,
        ctx.user,
        &ctx.settings.push_allowed_hosts,
        call.task_id.as_deref(),
        &call.params,
        now_ms(ctx),
    )
    .await?;
    Ok(ok(&call, result))
}

/// `GetTaskPushNotificationConfig` / `GET /tasks/{id}/pushNotificationConfigs/{configId}`.
pub async fn get<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    ensure_enabled(ctx.settings)?;
    let result = get_config(ctx.store, ctx.user, call.task_id.as_deref(), call.config_id.as_deref()).await?;
    Ok(ok(&call, result))
}

/// `ListTaskPushNotificationConfigs` / `GET /tasks/{id}/pushNotificationConfigs`.
pub async fn list<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    ensure_enabled(ctx.settings)?;
    let result = list_configs(ctx.store, ctx.user, call.task_id.as_deref()).await?;
    Ok(ok(&call, result))
}

/// `DeleteTaskPushNotificationConfig` / `DELETE /tasks/{id}/pushNotificationConfigs/{configId}`.
pub async fn delete<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    ensure_enabled(ctx.settings)?;
    let result =
        delete_config(ctx.store, ctx.user, call.task_id.as_deref(), call.config_id.as_deref(), now_ms(ctx)).await?;
    Ok(ok(&call, result))
}

/// Push body for a task: a `StreamResponse` with the current status update.
fn push_body(task: &Task) -> Option<String> {
    serde_json::to_string(&fold::status_update(task)).ok()
}

/// Where to send a config's push: its registered target and path, re-checked against the
/// current allow-list so a config stored under an older list is not delivered.
fn route<'t>(targets: &'t [PushTarget], allowed: &[String], config: &PushConfig) -> Option<(&'t Service, String)> {
    let url = ssrf::checked(&config.url, allowed).ok()?;
    let key = url.authority();
    targets.iter().find(|t| t.authority == key).map(|t| (&t.service, url.path))
}

/// Starts one push for `task` to `config` and returns its outcome future.
///
/// The PDK client dispatches the call when `post()` runs, so starting several pushes before
/// awaiting any lets them run concurrently. Failures are logged with the task and config ids
/// and a failure class only: never the URL (its query may carry secrets), the token, the
/// credentials or any body.
fn start<S: DataStorage>(
    ctx: &Ctx<'_, S>,
    task_id: &str,
    body: &str,
    config: &PushConfig,
) -> Option<impl std::future::Future<Output = bool>> {
    let label = format!("{task_id}/{}", config.id);
    let Some((service, path)) = route(ctx.push_targets, &ctx.settings.push_allowed_hosts, config) else {
        logger::warn!("{LOG} push {label} skipped: host not allowed");
        return None;
    };
    let auth = config.credentials.as_ref().map(|c| format!("Bearer {c}"));
    let mut headers = vec![("Content-Type", "application/json")];
    if let Some(a) = &auth {
        headers.push(("Authorization", a.as_str()));
    }
    if let Some(t) = &config.token {
        headers.push((NOTIFICATION_TOKEN_HEADER, t.as_str()));
    }
    let pending =
        ctx.client.request(service).path(&path).headers(headers).body(body.as_bytes()).timeout(PUSH_TIMEOUT).post();
    Some(async move {
        match pending.await {
            Ok(resp) if (200..300).contains(&resp.status_code()) => true,
            Ok(resp) => {
                logger::warn!("{LOG} push {label} rejected: HTTP {}", resp.status_code());
                false
            }
            Err(_) => {
                logger::warn!("{LOG} push {label} failed: transport error");
                false
            }
        }
    })
}

/// Sends one push per live config of the task, after a first-seen webhook event.
///
/// Best effort: outcomes are logged and never surface to the webhook caller. All pushes are
/// started before any is awaited, so the added latency is one [`PUSH_TIMEOUT`] at most.
pub async fn notify<S: DataStorage>(ctx: &Ctx<'_, S>, header: &TaskHeader) {
    let configs: Vec<PushConfig> =
        records::list(ctx.store, &header.task_id).await.iter().filter_map(PushConfig::from_record).collect();
    if configs.is_empty() {
        return;
    }
    let events = ctx.store.load_events(&header.task_id).await;
    let task = fold::task(header, &events, ctx.settings.escalated_state);
    let Some(body) = push_body(&task) else { return };
    let started: Vec<_> = configs.iter().filter_map(|c| start(ctx, &task.id, &body, c)).collect();
    let mut delivered = 0usize;
    for outcome in started {
        if outcome.await {
            delivered += 1;
        }
    }
    logger::debug!("{LOG} push for task {}: {delivered}/{} delivered", task.id, configs.len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::store::testutil::{block_on, FakeStorage};
    use crate::store::TaskHeader;
    use serde_json::json;

    const TOKEN: &str = "tok-SECRET-1";
    const CREDS: &str = "cred-SECRET-2";

    fn allowed() -> Vec<String> {
        vec!["hooks.example.com".to_string()]
    }

    fn store_with_task(fake: &FakeStorage) -> Store<'_, FakeStorage> {
        let store = Store::new(fake, "a");
        let header = TaskHeader { task_id: "t1".into(), user_id: "alice".into(), created_at_ms: 1, mode: Mode::Conversation };
        block_on(store.put_header(&header)).expect("header");
        store
    }

    fn full_params(id: &str) -> Value {
        json!({
            "taskId": "t1",
            "id": id,
            "url": "https://hooks.example.com/a2a?k=v",
            "token": TOKEN,
            "authentication": {"scheme": "Bearer", "credentials": CREDS},
        })
    }

    fn create(store: &Store<'_, FakeStorage>, user: &str, params: &Value) -> Result<Value, A2aError> {
        block_on(create_config(store, user, &allowed(), Some("t1"), params, 100))
    }

    fn invalid_msg(r: Result<Value, A2aError>) -> String {
        match r {
            Err(A2aError::InvalidParams(m)) => m,
            other => panic!("expected InvalidParams, got {other:?}"),
        }
    }

    #[test]
    fn get_and_list_do_not_return_credentials() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        let created = create(&store, "alice", &full_params("c1")).expect("create");
        let got = block_on(get_config(&store, "alice", Some("t1"), Some("c1"))).expect("get");
        let listed = block_on(list_configs(&store, "alice", Some("t1"))).expect("list");
        for v in [&created, &got, &listed["configs"][0]] {
            let text = v.to_string();
            assert!(!text.contains(TOKEN) && !text.contains(CREDS), "secret leaked: {text}");
            assert_eq!(v["id"], "c1");
            assert_eq!(v["taskId"], "t1");
            assert_eq!(v["url"], "https://hooks.example.com/a2a?k=v");
            assert_eq!(v["authentication"]["scheme"], "Bearer");
            assert!(v.get("token").is_none() && v["authentication"].get("credentials").is_none());
        }
        assert_eq!(listed["configs"].as_array().map(Vec::len), Some(1));
        assert_eq!(listed["nextPageToken"], "");
        // The secrets are kept for delivery.
        let stored = block_on(crate::store::push::get(&store, "t1", "c1")).expect("record");
        assert_eq!(stored.payload["token"], TOKEN);
        assert_eq!(stored.payload["credentials"], CREDS);
    }

    #[test]
    fn delete_is_tombstone() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        create(&store, "alice", &full_params("c1")).expect("create");
        create(&store, "alice", &full_params("c2")).expect("create");
        let r = block_on(delete_config(&store, "alice", Some("t1"), Some("c1"), 200)).expect("delete");
        assert_eq!(r, json!({}));
        assert!(matches!(block_on(get_config(&store, "alice", Some("t1"), Some("c1"))), Err(A2aError::TaskNotFound)));
        let listed = block_on(list_configs(&store, "alice", Some("t1"))).expect("list");
        assert_eq!(listed["configs"].as_array().map(Vec::len), Some(1));
        assert_eq!(listed["configs"][0]["id"], "c2");
        assert_eq!(fake.deletes.get(), 0, "delete writes a tombstone, never deletes a key");
        // Deleting again (or an unknown id) is idempotent.
        assert!(block_on(delete_config(&store, "alice", Some("t1"), Some("c1"), 300)).is_ok());
        assert!(block_on(delete_config(&store, "alice", Some("t1"), Some("nope"), 300)).is_ok());
        assert_eq!(fake.deletes.get(), 0);
    }

    #[test]
    fn overlong_config_id_rejected_on_get_and_delete() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        let long = "c".repeat(MAX_ID_LEN + 1);
        let g = block_on(get_config(&store, "alice", Some("t1"), Some(&long)));
        assert_eq!(invalid_msg(g), "id is too long");
        let d = block_on(delete_config(&store, "alice", Some("t1"), Some(&long), 1));
        assert_eq!(invalid_msg(d), "id is too long");
        let t = "t".repeat(MAX_ID_LEN + 1);
        assert!(matches!(
            block_on(list_configs(&store, "alice", Some(&t))),
            Err(A2aError::InvalidParams(_))
        ));
    }

    #[test]
    fn delete_unknown_id_writes_nothing() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        create(&store, "alice", &full_params("c1")).expect("create");
        let before = fake.writes.borrow().len();
        let r = block_on(delete_config(&store, "alice", Some("t1"), Some("nope"), 200)).expect("delete");
        assert_eq!(r, json!({}));
        assert_eq!(fake.writes.borrow().len(), before, "an unknown id must not write a tombstone");
        assert_eq!(block_on(records::own_records(&store, "t1")).len(), 1);
    }

    #[test]
    fn tombstone_clears_secrets() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        create(&store, "alice", &full_params("c1")).expect("create");
        block_on(delete_config(&store, "alice", Some("t1"), Some("c1"), 200)).expect("delete");
        let own = block_on(records::own_records(&store, "t1"));
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].config_id, "c1");
        assert!(own[0].deleted);
        assert_eq!(own[0].payload, Value::Null, "tombstone keeps no url, token or credentials");
    }

    #[test]
    fn tombstone_growth_is_bounded() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        for i in 0..100u64 {
            let params = json!({"id": format!("c{i}"), "url": "https://hooks.example.com/x"});
            block_on(create_config(&store, "alice", &allowed(), Some("t1"), &params, 100 + 2 * i)).expect("create");
            block_on(delete_config(&store, "alice", Some("t1"), Some(&format!("c{i}")), 101 + 2 * i)).expect("delete");
            let own = block_on(records::own_records(&store, "t1"));
            assert!(own.len() <= records::MAX_RECORDS_PER_REPLICA, "{} records after round {i}", own.len());
        }
        let params = json!({"id": "last", "url": "https://hooks.example.com/x"});
        block_on(create_config(&store, "alice", &allowed(), Some("t1"), &params, 1_000)).expect("create after churn");
    }

    #[test]
    fn create_rejected_when_record_cap_reached() {
        let fake = FakeStorage::default();
        let a = store_with_task(&fake);
        let b = Store::new(&fake, "b");
        block_on(async {
            a.register_replica().await.expect("register a");
            b.register_replica().await.expect("register b");
            // Configs held by replica b, all deleted through replica a: a's tombstones still
            // hide b's live-looking records, so none of them may be pruned.
            for i in 0..records::MAX_RECORDS_PER_REPLICA {
                records::upsert(&b, "t1", &format!("x{i}"), json!({"url": "https://hooks.example.com/x"}), 10).await.expect("upsert");
                delete_config(&a, "alice", Some("t1"), Some(&format!("x{i}")), 20).await.expect("delete");
            }
        });
        let msg = invalid_msg(create(&a, "alice", &full_params("c1")));
        assert_eq!(msg, "too many push notification records for this task");
        assert!(block_on(records::get(&a, "t1", "c1")).is_none());
        assert_eq!(block_on(records::own_records(&a, "t1")).len(), records::MAX_RECORDS_PER_REPLICA);
    }

    #[test]
    fn other_users_push_config_is_task_not_found() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        create(&store, "alice", &full_params("c1")).expect("create");
        let nf = |r: Result<Value, A2aError>| assert!(matches!(r, Err(A2aError::TaskNotFound)), "{r:?}");
        nf(create(&store, "bob", &full_params("c9")));
        nf(block_on(get_config(&store, "bob", Some("t1"), Some("c1"))));
        nf(block_on(list_configs(&store, "bob", Some("t1"))));
        nf(block_on(delete_config(&store, "bob", Some("t1"), Some("c1"), 200)));
        nf(block_on(list_configs(&store, "alice", Some("unknown"))));
        // Bob's delete did nothing.
        assert!(block_on(get_config(&store, "alice", Some("t1"), Some("c1"))).is_ok());
    }

    #[test]
    fn create_rejects_bad_input_without_echoing_it() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        let with = |patch: Value| {
            let mut p = full_params("c1");
            if let (Some(o), Some(extra)) = (p.as_object_mut(), patch.as_object()) {
                o.extend(extra.clone());
            }
            p
        };
        for (patch, what) in [
            (json!({"url": "http://hooks.example.com/a2a"}), "http"),
            (json!({"url": "https://169.254.169.254/latest"}), "metadata"),
            (json!({"url": format!("https://u:{TOKEN}@hooks.example.com/")}), "userinfo"),
            (json!({"url": "https://other.example.com/a2a"}), "not allow-listed"),
            (json!({"url": null}), "missing url"),
            (json!({"url": 5}), "non-string url"),
            (json!({"token": "bad token\r\n"}), "token with CRLF"),
            (json!({"authentication": {"scheme": "Basic", "credentials": CREDS}}), "non-bearer"),
            (json!({"authentication": {"scheme": "Bearer"}}), "bearer without credentials"),
            (json!({"id": "has space"}), "bad id"),
            (json!({"taskId": "t2"}), "task id mismatch"),
        ] {
            let msg = invalid_msg(create(&store, "alice", &with(patch)));
            assert!(!msg.contains(TOKEN) && !msg.contains(CREDS) && !msg.contains("example.com"), "{what}: {msg}");
        }
        // No allow-list means push is disabled: every URL is refused.
        let r = block_on(create_config(&store, "alice", &[], Some("t1"), &full_params("c1"), 100));
        invalid_msg(r);
        assert!(block_on(crate::store::push::list(&store, "t1")).is_empty(), "nothing stored");
    }

    #[test]
    fn create_generates_id_and_caps_configs() {
        let fake = FakeStorage::default();
        let store = store_with_task(&fake);
        let created = create(&store, "alice", &json!({"url": "https://hooks.example.com/x"})).expect("create");
        let id = created["id"].as_str().expect("generated id");
        assert!(!id.is_empty());
        assert!(created.get("authentication").is_none());
        for i in 1..MAX_CONFIGS_PER_TASK {
            create(&store, "alice", &json!({"id": format!("c{i}"), "url": "https://hooks.example.com/x"})).expect("create");
        }
        invalid_msg(create(&store, "alice", &json!({"id": "one-too-many", "url": "https://hooks.example.com/x"})));
        // Replacing an existing id is not a new config.
        create(&store, "alice", &json!({"id": "c1", "url": "https://hooks.example.com/y"})).expect("replace");
        let got = block_on(get_config(&store, "alice", Some("t1"), Some("c1"))).expect("get");
        assert_eq!(got["url"], "https://hooks.example.com/y");
    }
}
