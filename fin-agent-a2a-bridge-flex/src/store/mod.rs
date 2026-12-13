// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Gossip-safe storage: per-replica append-only keys, no deletes.
//!
//! Every value is stored as a JSON `String`: the PDK's default storage format is not
//! self-describing, so `serde_json::Value` and internally tagged enums cannot round-trip
//! through it directly, while a JSON string always can.

pub mod card;
pub mod counters;
pub mod escalate;
pub mod events;
pub mod push;
pub mod registry;
#[cfg(test)]
pub(crate) mod testutil;

pub use events::TaskHeader;
pub use registry::Store;
