// Copyright 2026 Salesforce, Inc. All rights reserved.
//! A2A v1.0 wire layer (pure): types, version gate, routing, errors.
pub mod error;
pub mod route;
// TODO(Task 9): remove once the streaming handlers consume the stream event types.
#[allow(dead_code)]
pub mod types;
pub mod version;
