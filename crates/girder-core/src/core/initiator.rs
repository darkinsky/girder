//! Process-local initiator attribution. Upstream `ctx.agents.withInitiator`.
//!
//! Ambient presence is neither liveness proof nor authorization. Host code that needs the
//! initiating agent for logging or nested tool attribution reads [`current_initiator`].

use crate::util::brand::AgentId;

tokio::task_local! {
    static INITIATOR: AgentId;
}

/// Runs `operation` with `agent` as the inherited initiator.
pub async fn with_initiator<T>(
    agent: AgentId,
    operation: impl std::future::Future<Output = T>,
) -> T {
    INITIATOR.scope(agent, operation).await
}

/// The initiating agent for the current task, when a boundary is active.
#[must_use]
pub fn current_initiator() -> Option<AgentId> {
    INITIATOR.try_with(Clone::clone).ok()
}

/// The initiating agent, or an error when no boundary is active.
///
/// # Errors
///
/// Returns a message when [`with_initiator`] is not on the stack.
pub fn require_initiator() -> Result<AgentId, String> {
    current_initiator().ok_or_else(|| "no agent initiator is active".to_owned())
}
