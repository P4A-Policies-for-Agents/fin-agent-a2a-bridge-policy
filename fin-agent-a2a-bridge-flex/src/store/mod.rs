// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Gossip-safe storage: per-replica append-only keys, no deletes.
//!
//! Every value is stored as a JSON `String`: the PDK's default storage format is not
//! self-describing, so `serde_json::Value` and internally tagged enums cannot round-trip
//! through it directly, while a JSON string always can.

// TODO(Task 7): remove once the pipeline consumes the store.
#![allow(dead_code)]

pub mod events;
pub mod push;
pub mod registry;
#[cfg(test)]
mod testutil;

#[allow(unused_imports)]
pub use events::TaskHeader;
#[allow(unused_imports)]
pub use registry::{Store, StoreError};
