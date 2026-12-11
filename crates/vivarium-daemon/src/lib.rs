//! Vivarium's per-user scheduler and newline-delimited Unix socket API.

#[doc(hidden)]
pub mod docker;
mod engine;
mod integration;
mod providers;
mod rpc;
mod store;

pub use engine::{AgentView, Backend, Daemon, Launch};
pub use integration::{configured_slice, gate_wait_limit, matches_shim, Paths};
pub use rpc::{Client, RpcError, CONNECTION_CAPACITY_MESSAGE};

pub const GATE_TEMPFAIL: i32 = 75;
