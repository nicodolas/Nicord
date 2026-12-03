//! Shared test infrastructure for integration tests (Phase 0).
//! Each file is one helper: mock HTTP server, mock WebSocket
//! gateway, fixtures, fake signed release artifacts.
//!
//! Not every helper is used by the first test (IT-01) yet — the
//! gateway + release fixtures land in later phases — so dead code
//! is allowed here on purpose.
#![allow(dead_code)]

pub mod fixture;
pub mod mock_gateway;
pub mod mock_http;
pub mod release_fixture;
