//! Connector accounts the Plugins page follows.
//!
//! Upstream is the `packages/connector` group: the CLI account runtime, Feishu, DingTalk, WeCom,
//! Tencent Meeting, pinned upstream skills, and the Linear, Notion, and Tencent Docs MCP
//! registrations. Cordis loading and the client page are not in this module. Page copy includes
//! the eight languages upstream ships with each plugin.

mod command;
mod context;
mod copy;
mod host;
mod perform;
mod present;
mod upstream;

pub use present::Kind;

pub use host::{
    admit_location, attach_prompt_mcp, contribute_from, contribute_prompts, mcp_credential_key,
    mcp_guidance, mcp_server_description, register_connector_account_methods,
    register_connector_account_methods_with, register_skills, ConnectorConfig, Host, LINEAR_URL,
    NAMESPACE, NOTION_URL, TENCENT_DOCS_URL,
};
