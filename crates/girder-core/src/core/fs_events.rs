//! Filesystem events produced by tools that already read or change files.
//!
//! Upstream `fs/observed` records what a tool actually saw, and the three intent waterfalls let a
//! listener refuse one write, edit, or delete before the disk changes. A process with no event bus
//! keeps the previous behaviour: the observation stays on the session, and the mutation proceeds.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::events::{Event, EventBus, Waterfall};
use super::observation::Observation;
use super::tools::ToolRunContext;

/// What a tool saw of one path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsObservedArgs {
    /// The path the tool resolved.
    pub path: String,
    /// `present` when the path existed, `absent` when it did not.
    pub kind: String,
    /// Size of the observed contents, when the path was present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Agent that made the observation.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Tool that made the observation.
    pub tool: String,
}

/// Recorded after a tool observes a path.
pub struct FsObserved;

impl Event for FsObserved {
    const NAME: &'static str = "fs/observed";
    type Args = FsObservedArgs;
}

/// A proposed filesystem mutation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsIntentArgs {
    /// The path about to change.
    pub path: String,
    /// `write`, `edit`, or `delete`.
    pub operation: String,
    /// Agent that requested the change.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Tool that requested the change.
    pub tool: String,
}

/// `Some` is a refusal. `None` lets the mutation proceed.
pub type FsIntent = Option<String>;

/// Single-slot decision before a write or create.
pub struct FsWriteIntent;

impl Waterfall for FsWriteIntent {
    const NAME: &'static str = "fs/write-intent";
    type Args = FsIntentArgs;
    type Out = FsIntent;
}

/// Single-slot decision before an edit.
pub struct FsEditIntent;

impl Waterfall for FsEditIntent {
    const NAME: &'static str = "fs/edit-intent";
    type Args = FsIntentArgs;
    type Out = FsIntent;
}

/// Single-slot decision before a delete.
pub struct FsDeleteIntent;

impl Waterfall for FsDeleteIntent {
    const NAME: &'static str = "fs/delete-intent";
    type Args = FsIntentArgs;
    type Out = FsIntent;
}

/// Publishes one observation when a bus is bound.
pub fn publish_observed(
    bus: &EventBus,
    context: &ToolRunContext,
    path: &Path,
    observation: &Observation,
) {
    let (kind, bytes) = match observation {
        Observation::Present(version) => ("present".to_owned(), Some(version.bytes)),
        Observation::Absent => ("absent".to_owned(), None),
    };
    bus.emit::<FsObserved>(FsObservedArgs {
        path: path.display().to_string(),
        kind,
        bytes,
        agent_id: context.execution.agent_id.as_str().to_owned(),
        tool: context.execution.name.clone(),
    });
}

/// Asks the bound bus whether one mutation may proceed.
///
/// No bus means allow. A listener that returns a reason without calling `next` refuses the change;
/// the terminal allows it.
pub async fn filesystem_intent(
    bus: Option<&EventBus>,
    context: &ToolRunContext,
    operation: &str,
    path: &Path,
) -> Result<(), String> {
    let Some(bus) = bus else {
        return Ok(());
    };
    let args = FsIntentArgs {
        path: path.display().to_string(),
        operation: operation.to_owned(),
        agent_id: context.execution.agent_id.as_str().to_owned(),
        tool: context.execution.name.clone(),
    };
    let refusal = match operation {
        "edit" => {
            bus.waterfall::<FsEditIntent, _>(args, |_| Box::pin(async { None }))
                .await
        }
        "delete" => {
            bus.waterfall::<FsDeleteIntent, _>(args, |_| Box::pin(async { None }))
                .await
        }
        _ => {
            bus.waterfall::<FsWriteIntent, _>(args, |_| Box::pin(async { None }))
                .await
        }
    };
    match refusal {
        Some(reason) if !reason.trim().is_empty() => Err(reason),
        Some(_) => Err(format!("filesystem {operation} was refused")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::core::events::{EventBus, Order};
    use crate::core::observation::{Observation, Version};
    use crate::core::tools::{ToolExecution, ToolRunContext};
    use crate::util::brand::{AgentId, ToolCallId};

    fn context() -> ToolRunContext {
        ToolRunContext::new(
            ToolExecution {
                call_id: ToolCallId::new("call").expect("id"),
                name: "write".to_owned(),
                arguments: "{}".to_owned(),
                agent_id: AgentId::new("agent").expect("id"),
            },
            tokio_util::sync::CancellationToken::new(),
        )
    }

    #[test]
    fn an_observation_reaches_a_listener() {
        let bus = EventBus::new();
        let seen = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&seen);
        bus.on::<FsObserved, _>("test", Order::Append, move |args| {
            *slot.lock().expect("lock") = Some(args);
        });
        publish_observed(
            &bus,
            &context(),
            Path::new("/work/a.txt"),
            &Observation::Present(Version::new(4, 1)),
        );
        let args = seen.lock().expect("lock").clone().expect("event");
        assert_eq!(args.kind, "present");
        assert_eq!(args.bytes, Some(4));
        assert_eq!(args.tool, "write");
        assert_eq!(args.agent_id, "agent");
    }

    #[tokio::test]
    async fn a_write_intent_can_refuse_without_blocking_an_edit() {
        let bus = EventBus::new();
        bus.on_waterfall::<FsWriteIntent, _>("test", Order::Append, |args, _next| {
            Box::pin(async move { Some(format!("held {}", args.path)) })
        });
        let ctx = context();
        let refused = filesystem_intent(Some(&bus), &ctx, "write", Path::new("/work/a.txt")).await;
        assert_eq!(refused, Err("held /work/a.txt".to_owned()));
        let edit = filesystem_intent(Some(&bus), &ctx, "edit", Path::new("/work/a.txt")).await;
        assert_eq!(edit, Ok(()));
        let open = filesystem_intent(None, &ctx, "delete", Path::new("/work/a.txt")).await;
        assert_eq!(open, Ok(()));
    }
}
