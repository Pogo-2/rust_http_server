//! Core library for the HTTP server.
//!
//! `main.rs` stays thin; logic lives here so it can be unit/integration tested.

pub mod config;
pub mod server;
pub mod telemetry;
