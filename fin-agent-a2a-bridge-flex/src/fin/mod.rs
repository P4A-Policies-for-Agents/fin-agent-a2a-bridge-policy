// Copyright 2026 Salesforce, Inc. All rights reserved.
//! Intercom Fin wire layer: models, client builders, webhook verification.
pub mod capabilities;
pub mod client;
pub mod model;
// TODO(Task 8): remove once the webhook handler uses it.
#[allow(dead_code)]
pub mod webhook;
