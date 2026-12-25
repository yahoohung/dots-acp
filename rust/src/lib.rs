//! Transport-independent ACP contracts and native Dot adapter components.
mod attachments;
pub mod auth;
pub mod continuity;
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
pub mod router;
pub mod rpc;
pub mod rpc_io;
pub mod server;
pub mod state;
pub mod transport;

mod turn;
pub mod v2_history;

pub const ADAPTER_ID: &str = "dots-acp";
pub const ADAPTER_DISPLAY_NAME: &str = "Dots";

pub const RELEASE_STATUS: &str = if env!("CARGO_PKG_VERSION_PRE").is_empty() {
    "stable"
} else {
    "candidate"
};

pub mod v2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_identity_uses_dots_display_name_and_dots_acp_id() {
        assert_eq!(ADAPTER_ID, "dots-acp");
        assert_eq!(ADAPTER_DISPLAY_NAME, "Dots");
        assert_ne!(ADAPTER_DISPLAY_NAME, "Dots ACP");
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
        assert_eq!(
            RELEASE_STATUS == "candidate",
            env!("CARGO_PKG_VERSION")
                .split('+')
                .next()
                .unwrap()
                .contains('-')
        );
    }
}

#[cfg(test)]
mod continuity_tests;
