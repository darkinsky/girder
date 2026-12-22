//! ACP and SDK bridges.
//!
//! Both speak newline-delimited JSON-RPC 2.0. The Remote methods in [`rpc`] are the same handlers
//! the stdio commands call, so a browser and a local process see one session table per process.

mod acp;
mod jsonrpc;
mod rpc;
mod sdk;
pub mod stdio_gate;

pub use acp::Server as AcpServer;
pub use rpc::{
    install_sdk_bundle, serve_acp_stdio, serve_acp_stdio_persistent, serve_acp_stdio_with_provider,
    serve_acp_stdio_with_provider_persistent, serve_acp_stdio_with_provider_persistent_routes,
    serve_sdk_stdio, serve_sdk_stdio_persistent, serve_sdk_stdio_persistent_with_attachments,
    serve_sdk_stdio_with_provider, serve_sdk_stdio_with_provider_persistent,
    serve_sdk_stdio_with_provider_persistent_and_attachments,
};
pub use sdk::Server as SdkServer;
pub use sdk::outcome_status;
pub use stdio_gate::{StdioGate, parse_acp, parse_sdk, stdin_end_exit};
