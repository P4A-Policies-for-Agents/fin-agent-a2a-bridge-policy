// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Fin Agent A2A Bridge: exposes Intercom's Fin Agent API as an A2A v1.0 agent.
//!
//! Module map: `a2a` (v1.0 wire layer), `fin` (Intercom wire layer), `store` (gossip-safe
//! storage), `fold` (task = fold of events), `handlers` (one module per operation family),
//! `identity` (caller user id), `guard` (size and rate caps).

mod a2a;
mod civil;
mod config;
mod fin;
mod fold;
mod generated;
mod guard;
mod handlers;
mod identity;
mod sse;
mod ssrf;
mod store;

#[cfg(test)]
mod tests;

use std::time::Duration;

use anyhow::{anyhow, Result};
use pdk::authentication::{Authentication, AuthenticationHandler};
use pdk::data_storage::{DataStorage, DataStorageBuilder};
use pdk::hl::timer::{Clock, Timer};
use pdk::hl::*;
use pdk::logger;
use pdk::metadata::Metadata;
use serde_json::Value;

use crate::a2a::error::{render, A2aError, Rendered};
use crate::a2a::route::{classify, jsonrpc_id, Binding, Call, Classification, Op};
use crate::a2a::version::{is_v1, VERSION_HEADER};
use crate::config::Settings;
use crate::generated::config::Config;
use crate::handlers::Reply;
use crate::store::Store;

const LOG: &str = "[fin-agent-a2a-bridge]";
const STORE_NAME: &str = "fin-agent-a2a-bridge";
const FALLBACK_REPLICA_ID: &str = "replica-0";
const AGENT_CARD_PATH: &str = "/.well-known/agent-card.json";

/// Everything a handler may use for one request. The only context passed to handlers.
pub struct Ctx<'a, S: DataStorage> {
    pub settings: &'a Settings,
    pub store: &'a Store<'a, S>,
    pub client: &'a HttpClient,
    /// The regional Intercom service registered in [`init`].
    pub fin: &'a Service,
    /// Request-scoped sleeps (wait loops) and the current time.
    pub timer: &'a Timer,
    /// The resolved caller identity (Fin `user.id`).
    pub user: &'a str,
    /// Push destinations registered in [`init`], one per `pushAllowedHosts` entry.
    pub push_targets: &'a [handlers::push::PushTarget],
    /// Gateway-facing base URL for the Agent Card interfaces (see `handlers::card::public_url`).
    pub public_url: &'a str,
}

/// Flex init: runs once per replica before `configure` and registers the Intercom cluster
/// and one cluster per `pushAllowedHosts` entry.
///
/// The `Service`s come from `fin::client::fin_service` and `handlers::push::targets`, which
/// `configure` also uses, so the cluster names derived from the authorities are identical in
/// both entrypoints. PDK 1.11 has no request-time service registration, which is why push
/// delivery is limited to allow-listed hosts. An invalid configuration skips registration
/// here; `configure` reports the error.
#[pdk::hl::entrypoint_flex]
fn init(abi: &dyn pdk::flex_abi::api::FlexAbi) -> Result<(), anyhow::Error> {
    // Never echo the raw bytes: they carry the access token and webhook secret.
    let parsed = serde_json::from_slice::<Config>(abi.get_configuration())
        .map_err(|e| e.to_string())
        .and_then(|c| Settings::from_config(&c))
        .and_then(|s| Ok((fin::client::fin_service(&s)?, handlers::push::targets(&s)?, s.host)));
    match parsed {
        Ok((fin, push_targets, fin_host)) => {
            abi.service_create(fin)?;
            for target in push_targets {
                // The Fin cluster already exists under this authority.
                if target.authority != fin_host {
                    abi.service_create(target.service)?;
                }
            }
        }
        // Generic on purpose: a serde error can quote configuration values.
        Err(_) => abi.log_warn(&format!("{LOG} services not registered: invalid configuration")),
    }
    abi.setup()?;
    Ok(())
}

/// Replica id for per-replica storage keys: the Flex instance name.
fn replica_id(metadata: &Metadata) -> String {
    let name = metadata.flex_metadata.flex_name.trim();
    if name.is_empty() {
        FALLBACK_REPLICA_ID.to_string()
    } else {
        name.to_string()
    }
}

/// The task store: remote (shared by every replica) with the task TTL.
#[cfg(not(test))]
fn open_storage(builder: &DataStorageBuilder, ttl_ms: u32) -> impl DataStorage {
    builder.remote(STORE_NAME, ttl_ms)
}

/// Test build: pdk-unit 1.11 backs remote storage with HTTP side calls, and its harness
/// cannot resume a request-body filter that awaits a timer after a side call (it forwards
/// the request upstream instead). The in-memory store has no side calls, so the pipeline
/// tests can drive the blocking wait. `Store` logic is the same; it is unit-tested on its
/// own against a fake storage.
#[cfg(test)]
fn open_storage(builder: &DataStorageBuilder, _ttl_ms: u32) -> impl DataStorage {
    builder.local(STORE_NAME)
}

struct Env<S: DataStorage> {
    settings: Settings,
    storage: S,
    replica_id: String,
    fin: Service,
    push_targets: Vec<handlers::push::PushTarget>,
    timer: Timer,
    base_path: String,
}

#[entrypoint]
async fn configure(
    launcher: Launcher,
    Configuration(bytes): Configuration,
    store_builder: DataStorageBuilder,
    clock: Clock,
    metadata: Metadata,
) -> Result<()> {
    // Never echo the raw bytes: they carry the access token and webhook secret.
    let config: Config = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow!("Failed to parse policy configuration: {e}"))?;
    let settings = Settings::from_config(&config).map_err(|e| anyhow!("Invalid configuration: {e}"))?;
    let fin = fin::client::fin_service(&settings).map_err(|e| anyhow!("Invalid configuration: {e}"))?;
    let push_targets = handlers::push::targets(&settings).map_err(|e| anyhow!("Invalid configuration: {e}"))?;
    let ttl = u32::try_from(settings.task_ttl_ms).unwrap_or(u32::MAX);
    let env = Env {
        storage: open_storage(&store_builder, ttl),
        replica_id: replica_id(&metadata),
        timer: clock.period(Duration::from_millis(settings.poll_interval_ms)),
        base_path: metadata.api_metadata.base_path.clone().unwrap_or_else(|| "/".to_string()),
        fin,
        push_targets,
        settings,
    };

    let store = Store::new(&env.storage, &env.replica_id);
    if let Err(e) = store.register_replica().await {
        // Healed on the next request by `ensure_registered`.
        logger::warn!("{LOG} replica registration failed: {e}");
    }
    logger::info!(
        "{LOG} configured: host={} intercom_version={} streaming={:?} replica={}",
        env.settings.host,
        env.settings.intercom_version,
        env.settings.streaming_mode,
        env.replica_id
    );

    let filter = on_request(|rs, client, auth: Authentication| dispatch(rs, client, auth, &env));
    launcher.launch(filter).await?;
    Ok(())
}

fn respond(r: Rendered, extra: Vec<(String, String)>) -> Flow<()> {
    let mut headers = vec![("content-type".to_string(), r.content_type.to_string())];
    headers.extend(extra);
    Flow::Break(Response::new(r.status).with_headers(headers).with_body(r.body))
}

fn respond_error(err: &A2aError, binding: Binding, rpc_id: Option<&Value>) -> Flow<()> {
    let extra = match err {
        A2aError::RateLimited { retry_after_s: Some(s) } => vec![("retry-after".to_string(), s.to_string())],
        _ => Vec::new(),
    };
    respond(render(err, binding, rpc_id), extra)
}

fn is_agent_card_path(path_only: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    path_only == AGENT_CARD_PATH || path_only.strip_prefix(base) == Some(AGENT_CARD_PATH)
}

/// True when the request path is the Fin webhook path, with or without the API base path
/// prefix. The gateway passes the full `:path` (base path included) to the filter.
fn is_webhook_path(path_only: &str, base: &str, webhook_path: &str) -> bool {
    let base = base.trim_end_matches('/');
    path_only == webhook_path || path_only.strip_prefix(base) == Some(webhook_path)
}

/// The request filter.
///
/// Order: agent card path first (GET only, served without the version gate or an identity;
/// other methods pass through), the webhook path, then
/// A2A classification, the body-size cap, the version gate on the classified binding, the
/// caller identity, and the operation handler.
async fn dispatch<S: DataStorage>(rs: RequestState, client: HttpClient, auth: Authentication, env: &Env<S>) -> Flow<()> {
    let headers_state = rs.into_headers_state().await;
    let h = headers_state.handler();
    let method = h.header(":method").unwrap_or_default();
    let path = h.header(":path").unwrap_or_default();
    let (path_only, query) = path.split_once('?').unwrap_or((path.as_str(), ""));

    let store = Store::new(&env.storage, &env.replica_id);
    // Re-assert our registry entry: a gossip conflict can drop it, which would hide this
    // replica's events and headers from every other replica's reads.
    if let Err(e) = store.ensure_registered().await {
        logger::warn!("{LOG} replica registry check failed: {e}");
    }

    let public_url = handlers::card::public_url(
        h.header(":authority").as_deref(),
        h.header("host").as_deref(),
        h.header("x-forwarded-proto").as_deref(),
        h.header(":scheme").as_deref(),
        &env.base_path,
    );
    if is_agent_card_path(path_only, &env.base_path) {
        if !method.eq_ignore_ascii_case("GET") {
            return Flow::Continue(());
        }
        let ctx = Ctx {
            settings: &env.settings,
            store: &store,
            client: &client,
            fin: &env.fin,
            timer: &env.timer,
            user: "", // the public card is not per user
            push_targets: &env.push_targets,
            public_url: &public_url,
        };
        // The card embeds the request's Host, so shared caches must key on it.
        let extra = vec![
            ("cache-control".to_string(), "public, max-age=60".to_string()),
            ("vary".to_string(), "Host, X-Forwarded-Proto".to_string()),
        ];
        return match handlers::card::public(&ctx).await {
            Ok(r) => respond(r, extra),
            Err(e) => respond_error(&e, Binding::HttpJson, None),
        };
    }
    // Fin webhooks are not A2A traffic: handled before classification and the version gate.
    if is_webhook_path(path_only, &env.base_path, &env.settings.webhook_path) && method.eq_ignore_ascii_case("POST") {
        let declared = h.header("content-length").and_then(|v| v.trim().parse::<usize>().ok());
        if declared.is_some_and(|n| n > handlers::webhook::MAX_WEBHOOK_BODY_BYTES) {
            return respond(handlers::webhook::payload_too_large(), Vec::new());
        }
        let signature = h.header(fin::webhook::SIGNATURE_HEADER);
        let state = headers_state.into_headers_body_state().await;
        let body = state.handler().body();
        let ingested = handlers::webhook::handle(&env.settings, &store, &body, signature.as_deref()).await;
        // Pushes go out only for a first sighting and never change the reply to Fin.
        if let Some(event) = &ingested.first_seen {
            if let Some(header) = store.load_header(&event.conversation_id).await {
                let ctx = Ctx {
                    settings: &env.settings,
                    store: &store,
                    client: &client,
                    fin: &env.fin,
                    timer: &env.timer,
                    user: &header.user_id,
                    push_targets: &env.push_targets,
                    public_url: "",
                };
                handlers::push::notify(&ctx, &header).await;
            }
        }
        return respond(ingested.reply, Vec::new());
    }

    // Classify on headers alone to learn whether this is A2A traffic and its binding.
    let binding = match classify(&method, &path, &env.base_path, b"") {
        Classification::NotA2a => return Flow::Continue(()),
        Classification::A2a(c) => c.binding,
        Classification::Reject(r) => r.binding,
        Classification::LegacyMethod => Binding::JsonRpc,
    };
    let declared_len = h.header("content-length").and_then(|v| v.trim().parse::<usize>().ok());
    if declared_len.is_some_and(|n| n > guard::MAX_A2A_BODY_BYTES) {
        return respond_error(&A2aError::PayloadTooLarge, binding, None);
    }
    let version_header = h.header(&VERSION_HEADER.to_ascii_lowercase());
    let identity = identity::resolve_user(
        &env.settings,
        |n| {
            h.headers()
                .into_iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v)
                .collect()
        },
        auth.authentication().and_then(|a| a.principal),
    );

    let state = headers_state.into_headers_body_state().await;
    let body = state.handler().body();
    if body.len() > guard::MAX_A2A_BODY_BYTES {
        return respond_error(&A2aError::PayloadTooLarge, binding, None);
    }

    #[cfg(test)]
    if let Some(flow) = tests::hook::handle(&method, path_only, &body, &store).await {
        return flow;
    }

    let classification = classify(&method, &path, &env.base_path, &body);
    let v1 = is_v1(version_header.as_deref(), query);
    let call = match classification {
        Classification::NotA2a => return Flow::Continue(()),
        Classification::LegacyMethod => {
            let id = jsonrpc_id(&body);
            let err = if v1 { A2aError::MethodNotFound } else { A2aError::VersionNotSupported };
            return respond_error(&err, Binding::JsonRpc, id.as_ref());
        }
        Classification::Reject(r) => {
            let err = if v1 { r.error } else { A2aError::VersionNotSupported };
            return respond_error(&err, r.binding, r.rpc_id.as_ref());
        }
        Classification::A2a(call) => call,
    };
    if !v1 {
        return respond_error(&A2aError::VersionNotSupported, call.binding, call.rpc_id.as_ref());
    }
    let Some(user) = identity else {
        return respond_error(
            &A2aError::InvalidParams("caller identity is missing".into()),
            call.binding,
            call.rpc_id.as_ref(),
        );
    };

    let ctx = Ctx {
        settings: &env.settings,
        store: &store,
        client: &client,
        fin: &env.fin,
        timer: &env.timer,
        user: &user,
        push_targets: &env.push_targets,
        public_url: &public_url,
    };
    let binding = call.binding;
    let rpc_id = call.rpc_id.clone();
    match run(&ctx, call).await {
        Ok(Reply::Json(r)) => respond(r, Vec::new()),
        Ok(Reply::Sse(body)) => respond(
            Rendered { status: 200, content_type: "text/event-stream", body },
            vec![("cache-control".to_string(), "no-cache".to_string())],
        ),
        Err(e) => respond_error(&e, binding, rpc_id.as_ref()),
    }
}

async fn run<S: DataStorage>(ctx: &Ctx<'_, S>, call: Call) -> Result<Reply, A2aError> {
    match call.op {
        Op::SendMessage => handlers::send::handle(ctx, call).await,
        Op::GetTask => handlers::tasks::get(ctx, call).await,
        Op::ListTasks => handlers::tasks::list(ctx, call).await,
        Op::CancelTask => handlers::tasks::cancel(ctx, call).await,
        Op::CreatePush => handlers::push::create(ctx, call).await,
        Op::GetPush => handlers::push::get(ctx, call).await,
        Op::ListPush => handlers::push::list(ctx, call).await,
        Op::DeletePush => handlers::push::delete(ctx, call).await,
        Op::GetExtendedAgentCard => Ok(handlers::ok(&call, handlers::card::extended(ctx, ctx.user).await?)),
        Op::SendStreamingMessage => handlers::stream::send(ctx, call).await,
        Op::SubscribeToTask => handlers::stream::subscribe(ctx, call).await,
    }
}

#[cfg(test)]
mod path_tests {
    use super::{is_agent_card_path, is_webhook_path};

    #[test]
    fn webhook_path_matches_with_and_without_api_base_path() {
        assert!(is_webhook_path("/fin/webhook", "/", "/fin/webhook"));
        assert!(is_webhook_path("/fin-agent-a2a-bridge-dev/fin/webhook", "/fin-agent-a2a-bridge-dev/", "/fin/webhook"));
        assert!(is_webhook_path("/fin-agent-a2a-bridge-dev/fin/webhook", "/fin-agent-a2a-bridge-dev", "/fin/webhook"));
        assert!(!is_webhook_path("/fin-agent-a2a-bridge-dev/", "/fin-agent-a2a-bridge-dev/", "/fin/webhook"));
        assert!(!is_webhook_path("/other/fin/webhook", "/fin-agent-a2a-bridge-dev/", "/fin/webhook"));
    }

    #[test]
    fn agent_card_path_matches_with_api_base_path() {
        assert!(is_agent_card_path("/fin-agent-a2a-bridge-dev/.well-known/agent-card.json", "/fin-agent-a2a-bridge-dev/"));
    }
}
