//! Transport-independent ACP contracts and native Dot adapter components.
mod attachments;
pub mod auth;
pub mod doctor;
pub mod engine;
pub mod framing;
mod history;
mod journal;
mod mcp;
mod native_fault;
pub mod prompt;
mod pty_io;
#[cfg(feature = "daily-usage")]
pub mod quota;
pub mod readiness;
pub mod receipt;
mod recovery;
pub mod rpc;
pub mod rpc_io;
pub mod server;
pub mod state;
pub mod transport;
mod turn;

pub const RELEASE_STATUS: &str = if env!("CARGO_PKG_VERSION_PRE").is_empty() {
    "stable"
} else {
    "candidate"
};
