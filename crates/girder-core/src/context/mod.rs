//! Host request context. Upstream `packages/context`.
//!
//! These modules add durable, model-visible context to a request. They are not Cordis plugin
//! loaders: Girder mounts the same decisions on the agent loop and the Remote methods the official
//! UI calls.

pub mod budget;
pub mod context;
pub mod inject;
pub mod instructions;
pub mod time;
pub mod tmux;
