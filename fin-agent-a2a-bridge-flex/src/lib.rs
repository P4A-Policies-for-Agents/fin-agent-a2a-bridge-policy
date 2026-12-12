// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Fin Agent A2A Bridge: exposes Intercom's Fin Agent API as an A2A v1.0 agent.
//!
//! Module map: `a2a` (v1.0 wire layer), `fin` (Intercom wire layer), `store` (gossip-safe
//! storage), `fold` (task = fold of events), `handlers` (one module per operation family).

#![allow(dead_code)] // modules are filled in by later tasks

mod a2a;
mod civil;
mod config;
mod fin;
mod fold;
mod generated;
mod guard;
mod handlers;
mod sse;
mod ssrf;
mod store;

use anyhow::{anyhow, Result};
use pdk::hl::*;
use pdk::logger;

use crate::config::Settings;
use crate::generated::config::Config;

#[entrypoint]
async fn configure(launcher: Launcher, Configuration(bytes): Configuration) -> Result<()> {
    // Never echo the raw bytes: they carry the access token and webhook secret.
    let config: Config = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow!("Failed to parse policy configuration: {e}"))?;
    let settings = Settings::from_config(&config).map_err(|e| anyhow!("Invalid configuration: {e}"))?;
    logger::info!(
        "[fin-agent-a2a-bridge] configured: host={} intercom_version={} streaming={:?}",
        settings.host,
        settings.intercom_version,
        settings.streaming_mode
    );

    // Task 7 replaces this pass-through with the real dispatcher.
    let filter = on_request(|_rs: RequestState| async { Flow::Continue(()) });
    launcher.launch(filter).await?;
    Ok(())
}
