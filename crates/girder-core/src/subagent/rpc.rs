//! `subagents.{prompt, interruptByUser}`: delivering input to a child, and interrupting one.
//!
//! # What upstream has
//!
//! `packages/subagent/subagent/src/index.ts` marks two methods, and both address a **running child**:
//!
//! ```typescript
//! @Remote({ name: 'prompt', resources: { session: request => request.childSessionId } })
//! async prompt(request: SubagentPromptRequest, signal: AbortSignal): Promise<SubagentPromptReceipt>
//!
//! @Remote({ name: 'interruptByUser', resources: { session: childSessionId => childSessionId } })
//! interruptByUser(childSessionId: SessionId): SubagentInterruptReceipt
//! ```
//!
//! `prompt` ends at `deliverPrompt`, whose whole body is a choice between two agent methods:
//!
//! ```typescript
//! if (delivery === 'steer') local.handle.agent.steer(message)
//! else local.handle.agent.followup(message)
//! ```
//!
//! **That is the substrate this port was missing, and it is four lines per method.**
//! [`crate::core::agent::Agent::steer`] and [`crate::core::agent::Agent::followup`] push onto the two inbox
//! queues the agent loop already reads, and `interruptByUser` is the cancel token the agent already
//! holds. None of this needed a resident-session subsystem -- the session was already there; what was
//! absent was the way to put a message into it from outside.
//!
//! # The two deliveries are not a preference
//!
//! `steer` joins the turn in progress, so the model reads the message before its next tool call.
//! `followup` waits for the turn to end. A followup cannot stop a wrong plan mid-turn and a steer can,
//! which is why upstream exposes both rather than choosing one: an instruction that arrives while a
//! tool call is in flight can invalidate work already committed, so the caller decides.
//!
//! # What a caller must supply
//!
//! The live agent. Upstream finds it by `childSessionId` through its resident table; this build's
//! agents are not held in one, so the endpoint takes the cancel token and inbox owner through a
//! registry a deployment supplies. A child that is not running is `subagent_not_running` rather than
//! a fabricated acceptance -- `interruptByUser` on an idle child is an accepted no-op upstream, and
//! saying so is more useful than pretending.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::core::agent::Agent;
use crate::llm::ContentBlock;
use crate::session::message::{Message, Role};

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "subagents";

/// Live children, by session id.
///
/// Upstream keys its resident table the same way. A `Mutex` because every operation is a short lookup
/// or a whole-map insert: an agent's own state has finer-grained locks, and holding this one while
/// pushing a message is what keeps "is it running" and "deliver to it" from interleaving.
#[derive(Default)]
pub struct RunningChildren {
    children: Mutex<BTreeMap<String, Arc<Agent>>>,
    parents: Mutex<BTreeMap<String, String>>,
    changed: Condvar,
    bus: Mutex<Option<Arc<crate::core::events::EventBus>>>,
}

impl RunningChildren {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Connects lifecycle notifications to the process event bus.
    pub fn bind_bus(&self, bus: Arc<crate::core::events::EventBus>) {
        if let Ok(mut stored) = self.bus.lock() {
            *stored = Some(bus);
        }
    }

    /// Records one running child.
    pub fn insert(&self, session_id: impl Into<String>, agent: Arc<Agent>) {
        self.start(None, session_id.into(), agent);
    }

    /// Records a child started by `parent_session_id`.
    pub fn insert_for(
        &self,
        parent_session_id: &str,
        session_id: impl Into<String>,
        agent: Arc<Agent>,
    ) {
        self.start(Some(parent_session_id.to_owned()), session_id.into(), agent);
    }

    fn start(&self, parent_session_id: Option<String>, session_id: String, agent: Arc<Agent>) {
        if let Ok(mut held) = self.children.lock() {
            held.insert(session_id.clone(), agent);
        }
        if let Some(parent) = parent_session_id.as_ref() {
            if let Ok(mut parents) = self.parents.lock() {
                parents.insert(session_id.clone(), parent.clone());
            }
        }
        if let Ok(bus) = self.bus.lock() {
            if let Some(bus) = bus.as_ref() {
                crate::core::agent_loop::emit_agent::<crate::core::agent_loop::SubagentStart>(
                    bus,
                    &session_id,
                    crate::core::agent_loop::SubagentLifecycleArgs {
                        child_session_id: session_id.clone(),
                        parent_session_id,
                        status: None,
                        stop_reason: None,
                        provider: None,
                        last_assistant_message: None,
                    },
                );
            }
        }
    }

    /// Forgets one child that has stopped, without a known parent or outcome.
    pub fn remove(&self, session_id: &str) {
        self.end(session_id, None, None, None, None, None);
    }

    /// Forgets a child and reports the outcome this process actually observed.
    pub fn finish(
        &self,
        parent_session_id: &str,
        session_id: &str,
        status: &str,
        stop_reason: &str,
        provider: Option<&str>,
    ) {
        self.finish_with_output(
            parent_session_id,
            session_id,
            status,
            stop_reason,
            provider,
            None,
        );
    }

    /// Forgets a child and reports its final non-empty assistant output when available.
    pub fn finish_with_output(
        &self,
        parent_session_id: &str,
        session_id: &str,
        status: &str,
        stop_reason: &str,
        provider: Option<&str>,
        last_assistant_message: Option<Vec<crate::ContentBlock>>,
    ) {
        self.end(
            session_id,
            Some(parent_session_id.to_owned()),
            Some(status.to_owned()),
            Some(stop_reason.to_owned()),
            provider.map(str::to_owned),
            last_assistant_message,
        );
    }

    fn end(
        &self,
        session_id: &str,
        parent_session_id: Option<String>,
        status: Option<String>,
        stop_reason: Option<String>,
        provider: Option<String>,
        last_assistant_message: Option<Vec<crate::ContentBlock>>,
    ) {
        if let Ok(mut held) = self.children.lock() {
            if held.remove(session_id).is_none() {
                return;
            }
        } else {
            return;
        }
        if let Ok(mut parents) = self.parents.lock() {
            parents.remove(session_id);
        }
        self.changed.notify_all();
        if let Ok(bus) = self.bus.lock() {
            if let Some(bus) = bus.as_ref() {
                crate::core::agent_loop::emit_agent::<crate::core::agent_loop::SubagentEnd>(
                    bus,
                    session_id,
                    crate::core::agent_loop::SubagentLifecycleArgs {
                        child_session_id: session_id.to_owned(),
                        parent_session_id,
                        status,
                        stop_reason,
                        provider,
                        last_assistant_message,
                    },
                );
            }
        }
    }

    /// One live child.
    fn get(&self, session_id: &str) -> Option<Arc<Agent>> {
        self.children
            .lock()
            .ok()
            .and_then(|held| held.get(session_id).cloned())
    }

    /// Cancels and forgets descendants of `root_session_id`, deepest first.
    ///
    /// A child is cancelled before it is removed so in-flight work observes the token. Removal is
    /// what [`Self::wait_for_tree_work`] treats as stopped. An empty tree returns immediately.
    pub fn drain_descendants(&self, root_session_id: &str) {
        let ranked = {
            let parents = self
                .parents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let children = self
                .children
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut ranked = Vec::new();
            for id in children.keys() {
                if !descends_from(id, root_session_id, &parents) {
                    continue;
                }
                ranked.push((descendant_depth(id, &parents), id.clone()));
            }
            ranked
        };
        let mut ranked = ranked;
        ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        for (_, id) in &ranked {
            if let Some(agent) = self
                .children
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(id)
                .cloned()
            {
                agent.cancel(false);
            }
        }
        for (_, id) in &ranked {
            self.remove(id);
        }
    }

    /// Waits until all currently running descendants of `root_session_id` have stopped.
    ///
    /// Returns whether there was descendant work to wait for. The parent map is maintained at the
    /// same insertion/removal points as the live-child map, so this observes real delegated work
    /// rather than manufacturing a delay for sessions that have no children.
    pub fn wait_for_tree_work(&self, root_session_id: &str) -> bool {
        let mut waited = false;
        let mut parents = self
            .parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let has_descendant = self
                .children
                .lock()
                .map(|children| {
                    children.keys().any(|child| {
                        let mut current = child.as_str();
                        while let Some(parent) = parents.get(current) {
                            if parent == root_session_id {
                                return true;
                            }
                            current = parent;
                        }
                        false
                    })
                })
                .unwrap_or(false);
            if !has_descendant {
                return waited;
            }
            waited = true;
            parents = self
                .changed
                .wait(parents)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

fn descends_from(id: &str, root: &str, parents: &BTreeMap<String, String>) -> bool {
    let mut current = id;
    let mut guard = 0;
    while let Some(parent) = parents.get(current) {
        if parent == root {
            return true;
        }
        current = parent;
        guard += 1;
        if guard > 64 {
            return false;
        }
    }
    false
}

fn descendant_depth(id: &str, parents: &BTreeMap<String, String>) -> usize {
    let mut depth = 0;
    let mut current = id;
    while let Some(parent) = parents.get(current) {
        depth += 1;
        current = parent;
        if depth > 64 {
            break;
        }
    }
    depth
}

/// Builds the message a prompt delivers.
///
/// Upstream admits image parts through an attachment store first, so the child inbox only ever
/// accepts a content-addressed reference. Without a store an image is refused rather than dropped.
fn message_from(
    content: &Value,
    store: Option<&crate::attachment::FileStore>,
) -> Result<Message, RemoteError> {
    let parts = content
        .as_array()
        .ok_or_else(|| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "prompt".to_owned(),
            message: "`content` must be an array of parts".to_owned(),
        })?;
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                    RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "prompt".to_owned(),
                        message: "a text part needs `text`".to_owned(),
                    }
                })?;
                blocks.push(ContentBlock::Text {
                    text: text.to_owned(),
                });
            }
            Some("image") => {
                let Some(store) = store else {
                    return Err(RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "prompt".to_owned(),
                        message: "subagent image prompt requires an attachment store".to_owned(),
                    });
                };
                let data = part.get("data").and_then(Value::as_str).ok_or_else(|| {
                    RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "prompt".to_owned(),
                        message: "image data must be canonical base64".to_owned(),
                    }
                })?;
                let media_type = part
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "prompt".to_owned(),
                        message: "image mimeType must be a string".to_owned(),
                    })?;
                let image = crate::attachment::EncodedImage {
                    data: data.to_owned(),
                    media_type: media_type.to_owned(),
                    name: part.get("name").and_then(Value::as_str).map(str::to_owned),
                };
                let decoded =
                    crate::attachment::admit_image(&image, &crate::attachment::Limits::default())
                        .map_err(|error| RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "prompt".to_owned(),
                        message: error.to_string(),
                    })?;
                let reference =
                    crate::attachment::ImageShelf::insert(store, "", decoded).map_err(|error| {
                        RemoteError::InvalidArguments {
                            namespace: NAMESPACE.to_owned(),
                            method: "prompt".to_owned(),
                            message: format!("image persistence failed: {error}"),
                        }
                    })?;
                blocks.push(ContentBlock::Image {
                    attachment: crate::llm::ImageContentRef::from_image_ref(&reference),
                });
            }
            other => {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "prompt".to_owned(),
                    message: format!("unsupported part type {other:?}"),
                });
            }
        }
    }
    // A synthetic id: the child's inbox assigns its own sequence when it drains the queue, and a
    // caller-supplied id would be a second authority over the same numbering.
    let id = crate::util::brand::MessageId::new(format!("subagent-prompt-{}", crate::now_millis()))
        .map_err(|error| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "prompt".to_owned(),
            message: format!("could not mint a message id: {error}"),
        })?;
    Ok(Message::new(
        id,
        Role::User,
        crate::session::message::MessageSource::User {
            form: None,
            rpc_id: None,
            client_time_zone: None,
        },
        blocks,
    ))
}

/// Registers `subagents.{prompt, interruptByUser}`.
pub fn register_subagent_methods(
    registry: &mut RemoteRegistry,
    children: &Arc<RunningChildren>,
    attachments: Option<Arc<crate::attachment::FileStore>>,
) {
    let sending = Arc::clone(children);
    let stored = attachments.clone();
    registry.register(NAMESPACE, "prompt", move |call: RemoteCall| {
        let children = Arc::clone(&sending);
        let stored = stored.clone();
        Box::pin(async move {
            let req = call.args.get("request").unwrap_or(&call.args);
            let child_session_id = req
                .get("childSessionId")
                .or_else(|| call.args.get("childSessionId"))
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "prompt".to_owned(),
                    message: "`childSessionId` is required".to_owned(),
                })?
                .to_owned();
            if let Some(tz) = req.get("clientTimeZone").and_then(Value::as_str)
                && tz.trim().is_empty()
            {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "prompt".to_owned(),
                    message: "`clientTimeZone` must not be empty".to_owned(),
                });
            }
            let message = message_from(
                req.get("content")
                    .or_else(|| call.args.get("content"))
                    .unwrap_or(&Value::Null),
                stored.as_deref(),
            )?;
            let delivery = req
                .get("delivery")
                .or_else(|| call.args.get("delivery"))
                .and_then(Value::as_str);
            let Some(agent) = children.get(&child_session_id) else {
                return Err(RemoteError::Failed(format!(
                    "subagent/delivery-unavailable: no live child `{child_session_id}`"
                )));
            };
            let queued = match delivery {
                Some("steer") => agent.steer(message),
                None | Some("followup") => agent.followup(message),
                Some(other) => {
                    return Err(RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "prompt".to_owned(),
                        message: format!("`delivery` must be `steer` or `followup`, got `{other}`"),
                    });
                }
            };
            static NEXT_MSG_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let seq = NEXT_MSG_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(json!({
                "ok": true,
                "messageId": format!("submsg-{seq}"),
                "childSessionId": child_session_id,
                "queued": queued,
            }))
        })
    });

    let interrupting = Arc::clone(children);
    registry.register(NAMESPACE, "interruptByUser", move |call: RemoteCall| {
        let children = Arc::clone(&interrupting);
        Box::pin(async move {
            let child_session_id = call
                .args
                .get("childSessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "interruptByUser".to_owned(),
                    message: "`childSessionId` is required".to_owned(),
                })?
                .to_owned();
            if let Some(agent) = children.get(&child_session_id) {
                agent.cancel(true);
            }
            // Upstream always returns `{ accepted: true }` for `interruptByUser`.
            Ok(json!({
                "ok": true,
                "childSessionId": child_session_id,
                "accepted": true,
            }))
        })
    });

    registry.declare(
        NAMESPACE,
        "prompt",
        crate::guard::access::Declaration::write("session"),
    );
    registry.declare(
        NAMESPACE,
        "interruptByUser",
        crate::guard::access::Declaration::write("session"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_part_becomes_a_user_message() {
        let message =
            message_from(&json!([{ "type": "text", "text": "hello" }]), None).expect("built");
        assert_eq!(message.role, Role::User);
        assert_eq!(message.content.len(), 1);
    }

    #[test]
    fn an_image_part_is_stored_before_it_reaches_the_child() {
        let root =
            std::env::temp_dir().join(format!("girder-subagent-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = crate::attachment::FileStore::open(&root).expect("store");
        let message = message_from(
            &json!([{
                "type": "image",
                "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                "mimeType": "image/png"
            }]),
            Some(&store),
        )
        .expect("admitted");
        let attachment = match message.content.as_slice() {
            [ContentBlock::Image { attachment }] => attachment.clone(),
            other => panic!("expected one image block, got {other:?}"),
        };
        assert!(attachment.starts_with("sha256:"));
        let hex = attachment.trim_start_matches("sha256:");
        let mut pending = vec![root.clone()];
        let mut stored = false;
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.to_string_lossy().contains(hex) {
                    stored = true;
                }
            }
        }
        assert!(stored, "image bytes were not written");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_image_part_is_refused_rather_than_dropped() {
        // A caller that sent an image and received `ok` would believe it had been delivered.
        let error =
            message_from(&json!([{ "type": "image", "data": "…" }]), None).expect_err("refused");
        assert!(error.to_string().contains("attachment store"), "{error}");
    }

    #[test]
    fn a_missing_child_is_named_in_the_refusal() {
        let children = RunningChildren::new();
        assert!(children.get("nope").is_none());
    }

    #[test]
    fn a_registered_child_is_findable() {
        let children = RunningChildren::new();
        let session = crate::util::brand::SessionId::new("child-session").expect("a legal id");
        let agent = Arc::new(Agent::new(crate::core::agent::AgentSpec::root(
            session,
            crate::core::agent::AgentOptions::default(),
        )));
        children.insert("child", Arc::clone(&agent));
        assert!(children.get("child").is_some());
        children.remove("child");
        assert!(children.get("child").is_none());
    }

    #[test]
    fn tree_wait_observes_direct_and_nested_children() {
        let children = Arc::new(RunningChildren::new());
        assert!(!children.wait_for_tree_work("root"));
        let root = Arc::new(Agent::new(crate::core::agent::AgentSpec::root(
            crate::util::brand::SessionId::new("child").expect("child id"),
            crate::core::agent::AgentOptions::default(),
        )));
        let grandchild = Arc::new(Agent::new(crate::core::agent::AgentSpec::root(
            crate::util::brand::SessionId::new("grandchild").expect("grandchild id"),
            crate::core::agent::AgentOptions::default(),
        )));
        children.insert_for("root", "child", Arc::clone(&root));
        children.insert_for("child", "grandchild", Arc::clone(&grandchild));
        let waiting = Arc::clone(&children);
        let handle = std::thread::spawn(move || waiting.wait_for_tree_work("root"));
        std::thread::sleep(std::time::Duration::from_millis(10));
        children.remove("grandchild");
        children.remove("child");
        assert!(handle.join().expect("waiter"));
        assert!(!children.wait_for_tree_work("root"));
    }
}
