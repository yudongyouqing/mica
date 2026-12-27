//! Cross-platform `mica-mux` daemon & v2 JSON-RPC / NDJSON control plane (#194 / #209).
//!
//! Strictly GUI-free (`mica-core` only; zero `mica-render`, `wgpu`, or Win32 windowing deps)
//! so the exact same crate compiles for Windows local daemon and Linux/macOS remote SSH hosts.

pub mod auth;
pub mod client;
pub mod domain;
pub mod endpoint;
pub mod gui_client;
pub mod gui_proto;
pub mod orphan;
pub mod protocol;
pub mod screen;
pub mod server;
pub mod snapshot;
pub mod transport;
pub mod tunnel;
