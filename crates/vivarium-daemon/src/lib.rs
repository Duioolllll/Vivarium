//! Vivarium's per-user scheduler and newline-delimited Unix socket API.

#[doc(hidden)]
pub mod docker;
mod engine;
mod integration;
#[allow(dead_code)] // engine wiring lands with the launch path (W-4)
mod providers;
mod rpc;
mod store;

pub use engine::{AgentView, Backend, Daemon, Launch};
pub use integration::{gate_wait_limit, matches_shim, Paths};
pub use rpc::{Client, RpcError};

pub const GATE_TEMPFAIL: i32 = 75;
