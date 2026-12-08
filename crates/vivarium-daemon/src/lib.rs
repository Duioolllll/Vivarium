//! Vivarium's per-user scheduler and newline-delimited Unix socket API.

mod engine;
mod integration;
mod rpc;
mod store;

pub use engine::{AgentView, Backend, Daemon, Launch};
pub use integration::{matches_shim, Paths};
pub use rpc::{Client, RpcError};

pub const GATE_TEMPFAIL: i32 = 75;
