//! The agent: identity, model selection, and the lifecycle a session-backed run needs.
//!
//! Upstream's `agent` is 1.8k lines. The part that has real semantics is **model selection**, because
//! it has three sources that disagree and a precedence rule between them; the rest is lifecycle.
//!
//! # The precedence rule
//!
//! | source | when it wins |
//! |---|---|
//! | recorded choice | a caller set one for the next step |
//! | last request | the session already routed something |
//! | live options | nothing else names both halves |
//!
//! The order is not arbitrary. A recorded choice is an explicit instruction and must survive a
//! restart; the last request is evidence of what worked; the live options are a default that applies
//! only when the session has no history. Choosing live options first would silently undo a caller's
//! explicit switch on the next step.
//!
//! # Why a partial selection is not a selection
//!
//! A provider without a model, or a model without a provider, is not a choice: neither half can be
//! resolved alone, and treating them as fallbacks separately would pair a provider with a model that
//! another source named. Every candidate here is all-or-nothing.
//!
//! # Why "next" and "last used" are separate
//!
//! A UI shows both: what the next step will use, and what the last one did. Collapsing them makes a
//! switch invisible until the step runs, and makes a failed switch look like it took effect.

use std::sync::Arc;

use crate::util::brand::SessionId;

/// A complete provider, model, and optional reasoning effort.
///
/// Complete by construction: a struct with two required fields cannot represent "provider but no
/// model", which is the state that produces a request nobody can route.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelSelection {
    /// The registered provider route.
    pub provider: String,
    /// The provider-owned model id.
    pub model: String,
    /// The adapter-owned reasoning effort, when one was chosen.
    ///
    /// Omitted from the wire when absent rather than serialized as null: a log entry that names a
    /// null effort is indistinguishable from one where the field was never set.
    ///
    /// The published name is `reasoningEffort`. `reasoning_effort` still deserializes so a log
    /// written before the rename keeps its effort.
    #[serde(
        rename = "reasoningEffort",
        alias = "reasoning_effort",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<String>,
}

impl ModelSelection {
    /// Builds a selection.
    #[must_use]
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            reasoning_effort: None,
        }
    }

    /// Adds a reasoning effort.
    #[must_use]
    pub fn with_reasoning(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }
}

/// The live options an agent was created with.
///
/// Both halves or neither: a `provider` without a `model` is not a usable default, and accepting it
/// would let the fallback chain produce an unroutable request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentOptions {
    /// The provider route.
    pub provider: Option<String>,
    /// The model id.
    pub model: Option<String>,
    /// The reasoning effort.
    pub reasoning_effort: Option<String>,
    /// The per-request output cap.
    pub max_tokens: Option<u64>,
}

impl AgentOptions {
    /// Builds options naming a route.
    #[must_use]
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: Some(provider.into()),
            model: Some(model.into()),
            reasoning_effort: None,
            max_tokens: None,
        }
    }

    /// Sets the output cap.
    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Sets the reasoning effort.
    #[must_use]
    pub fn with_reasoning(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }

    /// The selection these options name, when they name both halves.
    ///
    /// `None` for a partial pair rather than a selection with an empty half: callers must not be able
    /// to build an unroutable request from a fallback.
    #[must_use]
    pub fn selection(&self) -> Option<ModelSelection> {
        match (&self.provider, &self.model) {
            (Some(provider), Some(model)) => Some(ModelSelection {
                provider: provider.clone(),
                model: model.clone(),
                reasoning_effort: self.reasoning_effort.clone(),
            }),
            _ => None,
        }
    }
}

/// What the model-selection state reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelSelectionView {
    /// The selection the next step will use, or `None` while the live options supply it.
    pub next: Option<ModelSelection>,
    /// The selection the latest recorded request used.
    pub last_used: Option<ModelSelection>,
}

/// Why a selection was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SelectionError {
    /// The route does not exist.
    #[error("no provider route named `{provider}`")]
    UnknownProvider {
        /// The route.
        provider: String,
    },

    /// The route exists but does not serve that model.
    #[error("route `{provider}` does not serve model `{model}`")]
    UnknownModel {
        /// The route.
        provider: String,
        /// The model.
        model: String,
    },
}

/// Where a selection came from, for diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionSource {
    /// A caller recorded it for the next step.
    Recorded,
    /// The session's last routed request named it.
    LastUsed,
    /// The agent's live options named it.
    Options,
}

/// The model-selection state machine.
#[derive(Clone, Debug, Default)]
pub struct ModelSelectionState {
    recorded: Option<ModelSelection>,
    last_used: Option<ModelSelection>,
    options: AgentOptions,
}

impl ModelSelectionState {
    /// Creates a state from live options.
    #[must_use]
    pub fn new(options: AgentOptions) -> Self {
        Self {
            recorded: None,
            last_used: None,
            options,
        }
    }

    /// The client-visible view.
    #[must_use]
    pub fn view(&self) -> ModelSelectionView {
        ModelSelectionView {
            next: self.next(),
            last_used: self.last_used.clone(),
        }
    }

    /// The selection the next step will use.
    ///
    /// The precedence is recorded, then last used, then live options. Choosing live options first
    /// would silently undo a caller's explicit switch on the next step.
    #[must_use]
    pub fn next(&self) -> Option<ModelSelection> {
        self.current().0
    }

    /// The selection and its source.
    #[must_use]
    pub fn current(&self) -> (Option<ModelSelection>, Option<SelectionSource>) {
        if let Some(recorded) = &self.recorded {
            return (Some(recorded.clone()), Some(SelectionSource::Recorded));
        }
        if let Some(last) = &self.last_used {
            return (Some(last.clone()), Some(SelectionSource::LastUsed));
        }
        match self.options.selection() {
            Some(selection) => (Some(selection), Some(SelectionSource::Options)),
            None => (None, None),
        }
    }

    /// Records a selection for the next step.
    ///
    /// Recording an equal selection is a no-op, so a UI that re-sends its current choice does not
    /// write a log entry per click.
    ///
    /// # Errors
    ///
    /// Never in this implementation, but the signature leaves room for a route check: a selection
    /// naming a route that is not mounted is a caller bug worth reporting where it happens rather
    /// than at request time.
    pub fn record(&mut self, selection: ModelSelection) -> Result<bool, SelectionError> {
        if self.recorded.as_ref() == Some(&selection) {
            return Ok(false);
        }
        self.recorded = Some(selection);
        Ok(true)
    }

    /// Clears a recorded selection, falling back to the last request.
    ///
    /// Returns whether anything was cleared, so a caller can avoid a no-op log entry.
    pub fn clear_recorded(&mut self) -> bool {
        self.recorded.take().is_some()
    }

    /// Records the selection a request actually used.
    pub fn note_used(&mut self, selection: ModelSelection) {
        self.last_used = Some(selection);
    }

    /// Replaces the live options.
    pub fn set_options(&mut self, options: AgentOptions) {
        self.options = options;
    }

    /// The live options.
    #[must_use]
    pub fn options(&self) -> &AgentOptions {
        &self.options
    }
}

/// Validates a selection against a route registry.
///
/// A free function rather than a method on the state: the state must stay usable without a registry
/// (a resumed session may not have its providers mounted yet), while a caller that *does* have one
/// can check before recording.
///
/// # Errors
///
/// Returns [`SelectionError::UnknownProvider`] or [`SelectionError::UnknownModel`].
pub fn validate(
    selection: &ModelSelection,
    registry: &crate::llm::providers::RouteRegistry,
) -> Result<(), SelectionError> {
    let route = registry
        .get(&selection.provider)
        .map_err(|_| SelectionError::UnknownProvider {
            provider: selection.provider.clone(),
        })?;
    if route.model(&selection.model).is_none() {
        return Err(SelectionError::UnknownModel {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
        });
    }
    Ok(())
}

/// What an agent is created with.
#[derive(Clone, Debug)]
pub struct AgentSpec {
    /// Its identity, which is also its session id.
    pub session_id: SessionId,
    /// Its options.
    pub options: AgentOptions,
    /// The working directory it operates in.
    pub cwd: Option<std::path::PathBuf>,
    /// The delegation depth, for a subagent.
    pub depth: crate::subagent::Depth,
}

impl AgentSpec {
    /// Builds a root agent's spec.
    #[must_use]
    pub fn root(session_id: SessionId, options: AgentOptions) -> Self {
        Self {
            session_id,
            options,
            cwd: None,
            depth: crate::subagent::Depth::root(),
        }
    }

    /// Sets the working directory.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<std::path::PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Sets the delegation depth.
    #[must_use]
    pub fn with_depth(mut self, depth: crate::subagent::Depth) -> Self {
        self.depth = depth;
        self
    }
}

/// The agent handle: identity and mutable state behind one lock.
///
/// Lifecycle phase of an [`Agent`] (aligns with upstream `idle | maintenance | running`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentPhase {
    /// No turn or maintenance task is active.
    #[default]
    Idle,
    /// Exclusive background maintenance (such as compaction or repair) is running.
    Maintenance,
    /// A conversation turn is actively driving the loop.
    Running,
}

/// A `Mutex` rather than `&mut self` because the loop, a UI, and a model selector all need to read
/// and write the selection, and they are not one task.
pub struct Agent {
    spec: AgentSpec,
    selection: std::sync::Mutex<ModelSelectionState>,
    inbox: std::sync::Mutex<crate::api::inbox::Inbox>,
    /// Replaced after a cancel. A `CancellationToken` cannot be cleared, so the next turn needs a new one.
    cancel: std::sync::Mutex<tokio_util::sync::CancellationToken>,
    phase: std::sync::Mutex<AgentPhase>,
    wake_requested: std::sync::atomic::AtomicBool,
    phase_notify: std::sync::Arc<tokio::sync::Notify>,
    /// Wakes passive session observers after the inbox changes.
    activity: std::sync::Mutex<Option<std::sync::Arc<tokio::sync::Notify>>>,
    /// Receives inbox notices. Absent until the runtime binds the bus.
    bus: std::sync::Mutex<Option<std::sync::Arc<crate::core::events::EventBus>>>,
    /// Durable log that records `agent/inbox/spliced`. Absent until the runtime binds the session.
    session: std::sync::Mutex<Option<std::sync::Arc<dyn crate::session::Session>>>,
    /// Splices waiting to be appended. Flushed by [`Agent::flush_inbox`].
    pending_splices: std::sync::Mutex<Vec<crate::session::SessionEvent>>,
    /// In-flight persist tasks started when a session is bound.
    persist_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Weak self-handle so a splice can persist without waiting for the next loop boundary.
    handle: std::sync::Mutex<std::sync::Weak<Agent>>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("session_id", &self.spec.session_id)
            .finish_non_exhaustive()
    }
}

/// Wakes session control after an inbox edit.
///
/// `notify_waiters` does not store a permit. A control stream enables this before it reads the
/// live queues, so a steer that lands in that window still produces an `inbox` frame.
pub fn inbox_changes() -> std::sync::Arc<tokio::sync::Notify> {
    static CHANGES: std::sync::OnceLock<std::sync::Arc<tokio::sync::Notify>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(CHANGES.get_or_init(|| std::sync::Arc::new(tokio::sync::Notify::new())))
}

enum InboxNotice {
    Inserted,
    Claimed,
    Discarded,
}

impl Agent {
    /// Creates an agent.
    #[must_use]
    pub fn new(spec: AgentSpec) -> Self {
        let selection = ModelSelectionState::new(spec.options.clone());
        Self {
            spec,
            selection: std::sync::Mutex::new(selection),
            inbox: std::sync::Mutex::new(crate::api::inbox::Inbox::new()),
            cancel: std::sync::Mutex::new(tokio_util::sync::CancellationToken::new()),
            phase: std::sync::Mutex::new(AgentPhase::Idle),
            wake_requested: std::sync::atomic::AtomicBool::new(false),
            phase_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            activity: std::sync::Mutex::new(None),
            bus: std::sync::Mutex::new(None),
            session: std::sync::Mutex::new(None),
            pending_splices: std::sync::Mutex::new(Vec::new()),
            persist_tasks: std::sync::Mutex::new(Vec::new()),
            handle: std::sync::Mutex::new(std::sync::Weak::new()),
        }
    }

    /// Records the owning [`Arc`] so inbox mutations can persist immediately.
    pub fn bind_handle(self: &std::sync::Arc<Self>) {
        *self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::sync::Arc::downgrade(self);
    }

    /// Binds the durable session that records inbox splices.
    pub fn bind_session(&self, session: std::sync::Arc<dyn crate::session::Session>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session);
        self.schedule_inbox_persist();
    }

    /// Restores the inbox from a session log. Invalid splices leave the inbox empty rather than
    /// applying a prefix the next splice would mis-address.
    pub fn restore_inbox(&self, events: &[crate::session::SessionEvent]) {
        if let Ok(inbox) = crate::api::inbox::Inbox::from_events(events) {
            *self.lock_inbox() = inbox;
        }
    }

    /// Appends every queued inbox splice to the bound session.
    ///
    /// # Errors
    ///
    /// Returns the session error when a splice cannot be written. The live inbox already holds the
    /// edit; a failed flush is retried by the next caller rather than rolled back, because rolling
    /// back would drop input the user already typed.
    pub async fn flush_inbox(&self) -> Result<(), crate::session::SessionError> {
        let inflight = std::mem::take(
            &mut *self
                .persist_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for task in inflight {
            let _ = task.await;
        }
        let session = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(session) = session else {
            self.pending_splices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            return Ok(());
        };
        let pending = std::mem::take(
            &mut *self
                .pending_splices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for event in pending {
            session.append(event).await?;
        }
        Ok(())
    }

    fn queue_splice(&self, splice: &crate::api::inbox::Splice, outcome: Option<&str>) {
        self.pending_splices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(splice.to_event(outcome));
        self.schedule_inbox_persist();
    }

    /// Writes queued splices as soon as a session is available.
    ///
    /// Upstream appends `agent/inbox/spliced` on every inbox mutation. A bare [`Agent::new`] that
    /// later binds a session persists the same way: a runtime schedules the write, and a caller
    /// without a runtime appends immediately so tests cannot silently lose splices.
    fn schedule_inbox_persist(&self) {
        let session = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(session) = session else {
            return;
        };
        let pending = std::mem::take(
            &mut *self
                .pending_splices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if pending.is_empty() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let task = runtime.spawn(async move {
                for event in pending {
                    let _ = session.append(event).await;
                }
            });
            self.persist_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(task);
        } else {
            for event in pending {
                let _ = futures::executor::block_on(session.append(event));
            }
        }
    }

    /// Current lifecycle phase.
    #[must_use]
    pub fn phase(&self) -> AgentPhase {
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Marks the agent as actively running a turn.
    pub fn begin_running(&self) {
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = AgentPhase::Running;
        self.wake_requested
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Marks the agent idle and wakes any [`Self::when_idle`] waiters.
    pub fn finish_running(&self) {
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = AgentPhase::Idle;
        self.phase_notify.notify_waiters();
    }

    /// Records that a caller wants this agent woken once its current phase settles.
    pub fn request_wake(&self) {
        self.wake_requested
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Consumes and returns any pending wake request.
    #[must_use]
    pub fn take_wake_requested(&self) -> bool {
        self.wake_requested
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Waits until the agent enters [`AgentPhase::Idle`].
    pub async fn when_idle(&self) {
        loop {
            let notified = self.phase_notify.notified();
            if self.phase() == AgentPhase::Idle {
                return;
            }
            notified.await;
        }
    }

    /// Runs an exclusive maintenance task while the agent is idle.
    ///
    /// # Errors
    ///
    /// Returns the current non-idle [`AgentPhase`] if a turn or another maintenance task is active.
    pub async fn run_maintenance<F, Fut, T>(&self, task: F) -> Result<T, AgentPhase>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        {
            let mut phase = self
                .phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *phase != AgentPhase::Idle {
                return Err(*phase);
            }
            *phase = AgentPhase::Maintenance;
        }
        let outcome = task().await;
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = AgentPhase::Idle;
        self.phase_notify.notify_waiters();
        Ok(outcome)
    }

    /// Publishes inbox changes on `bus`, scoped to this agent.
    pub fn bind_bus(&self, bus: std::sync::Arc<crate::core::events::EventBus>) {
        *self
            .bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bus);
    }

    /// Forwards inbox changes to `wake`.
    ///
    /// The runtime binds the agent it starts. A queue edit then wakes `observeState` without a poll.
    pub fn bind_activity(&self, wake: std::sync::Arc<tokio::sync::Notify>) {
        *self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wake);
    }

    fn note_inbox(&self, notice: InboxNotice, target: &str, count: usize) {
        if count == 0 {
            return;
        }
        let Some(bus) = self
            .bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let id = self.spec.session_id.as_str().to_owned();
        let args = crate::core::agent_loop::AgentInboxArgs {
            session_id: id.clone(),
            agent_id: id.clone(),
            target: target.to_owned(),
            count: u64::try_from(count).unwrap_or(u64::MAX),
        };
        match notice {
            InboxNotice::Inserted => {
                crate::core::agent_loop::emit_agent::<crate::core::agent_loop::AgentInboxInserted>(
                    &bus, &id, args,
                );
            }
            InboxNotice::Claimed => {
                crate::core::agent_loop::emit_agent::<crate::core::agent_loop::AgentInboxClaimed>(
                    &bus, &id, args,
                );
            }
            InboxNotice::Discarded => {
                crate::core::agent_loop::emit_agent::<crate::core::agent_loop::AgentInboxDiscarded>(
                    &bus, &id, args,
                );
            }
        }
    }

    fn poke(&self) {
        if let Some(wake) = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            wake.notify_waiters();
        }
        inbox_changes().notify_waiters();
    }

    /// Its identity.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.spec.session_id
    }

    /// Its working directory.
    #[must_use]
    pub fn cwd(&self) -> Option<&std::path::Path> {
        self.spec.cwd.as_deref()
    }

    /// Its delegation depth.
    #[must_use]
    pub fn depth(&self) -> crate::subagent::Depth {
        self.spec.depth
    }

    /// The token that cancels its current turn.
    #[must_use]
    pub fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The model selection view.
    #[must_use]
    pub fn model_view(&self) -> ModelSelectionView {
        self.lock_selection().view()
    }

    /// The selection for the next step.
    #[must_use]
    pub fn next_model(&self) -> Option<ModelSelection> {
        self.lock_selection().next()
    }

    /// Records a selection for the next step.
    ///
    /// # Errors
    ///
    /// See [`ModelSelectionState::record`].
    pub fn select_model(&self, selection: ModelSelection) -> Result<bool, SelectionError> {
        self.lock_selection().record(selection)
    }

    /// Notes the selection a request used.
    pub fn note_model_used(&self, selection: ModelSelection) {
        self.lock_selection().note_used(selection);
    }

    /// Applies a splice to the inbox.
    ///
    /// # Errors
    ///
    /// See [`crate::api::inbox::Inbox::apply`].
    pub fn splice_inbox(
        &self,
        splice: &crate::api::inbox::Splice,
    ) -> Result<crate::api::inbox::Inbox, crate::api::inbox::InboxError> {
        let applied = self.lock_inbox().apply(splice)?;
        self.queue_splice(splice, None);
        if !splice.inserted.is_empty() {
            self.note_inbox(
                InboxNotice::Inserted,
                splice.target.as_str(),
                splice.inserted.len(),
            );
        }
        if splice.removed > 0 {
            self.note_inbox(
                InboxNotice::Discarded,
                splice.target.as_str(),
                splice.removed,
            );
        }
        self.poke();
        Ok(applied)
    }

    /// The pending inbox state, as a detached copy.
    #[must_use]
    pub fn inbox_state(&self) -> crate::api::inbox::Inbox {
        self.lock_inbox().clone()
    }

    /// Takes the queued next-turn messages, emptying that queue.
    ///
    /// A mutate-in-place operation rather than `inbox_state().take_turn()`: the latter drains a
    /// detached copy and leaves the agent's queue untouched, so a loop that used it would read the
    /// same messages on every turn and never make progress.
    pub fn take_queued_turn(&self) -> Vec<crate::session::message::Message> {
        let taken = self.lock_inbox().take_turn();
        if !taken.is_empty() {
            self.queue_splice(
                &crate::api::inbox::Splice::remove(
                    crate::api::inbox::Target::NextTurn,
                    0,
                    taken.len(),
                ),
                Some("claim"),
            );
            self.note_inbox(InboxNotice::Claimed, "next-turn", taken.len());
            self.poke();
        }
        taken
    }

    /// Queues a message to be seen at the next step boundary.
    ///
    /// Upstream's `agent.steer`: the message joins the turn in progress, so the model reads it before
    /// its next tool call rather than after the turn ends. The distinction from [`Self::followup`] is
    /// the whole reason both exist -- a steer can stop a wrong plan mid-turn, a followup cannot.
    ///
    /// Returns the inbox length after the push, which is what a caller needs to render "3 queued".
    pub fn steer(&self, message: crate::session::message::Message) -> usize {
        let mut inbox = self.lock_inbox();
        let start = inbox.next_step().len();
        let splice = crate::api::inbox::Splice {
            target: crate::api::inbox::Target::NextStep,
            start,
            removed: 0,
            inserted: vec![message],
        };
        let applied = inbox.apply(&splice);
        let len = inbox.len();
        drop(inbox);
        if applied.is_ok() {
            self.queue_splice(&splice, None);
            self.note_inbox(InboxNotice::Inserted, "next-step", 1);
        }
        self.poke();
        len
    }

    /// Queues a message for the next step without waking the driver.
    ///
    /// Upstream `agent.inject()`. The message is durable on the inbox; a running turn sees it at
    /// the next step boundary, and an idle agent does not start a turn until something else wakes it.
    pub fn inject(&self, message: crate::session::message::Message) -> usize {
        let mut inbox = self.lock_inbox();
        let start = inbox.next_step().len();
        let splice = crate::api::inbox::Splice {
            target: crate::api::inbox::Target::NextStep,
            start,
            removed: 0,
            inserted: vec![message],
        };
        let applied = inbox.apply(&splice);
        let len = inbox.len();
        drop(inbox);
        if applied.is_ok() {
            self.queue_splice(&splice, Some("inject"));
            self.note_inbox(InboxNotice::Inserted, "next-step", 1);
        }
        len
    }

    /// Queues a message for the turn after this one.
    ///
    /// Upstream's `agent.followup`. A followup is what a subagent prompt becomes when the child is
    /// already working: the message waits for the current turn to finish rather than interrupting it,
    /// because an instruction that arrives mid-tool-call can invalidate work already committed.
    pub fn followup(&self, message: crate::session::message::Message) -> usize {
        let mut inbox = self.lock_inbox();
        let start = inbox.next_turn().len();
        let splice = crate::api::inbox::Splice {
            target: crate::api::inbox::Target::NextTurn,
            start,
            removed: 0,
            inserted: vec![message],
        };
        let applied = inbox.apply(&splice);
        let len = inbox.len();
        drop(inbox);
        if applied.is_ok() {
            self.queue_splice(&splice, None);
            self.note_inbox(InboxNotice::Inserted, "next-turn", 1);
        }
        self.poke();
        len
    }

    /// Whether the next-step queue still holds input. Upstream continues a turn while this is true.
    #[must_use]
    pub fn has_queued_step(&self) -> bool {
        !self.lock_inbox().next_step().is_empty()
    }

    /// Whether either inbox queue still holds input. Upstream `inbox.hasPending`.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.lock_inbox().is_empty()
    }

    /// Claims the batch proposed for one step. Upstream `inbox.claim`.
    ///
    /// Every next-step message is taken. A next-turn boundary also takes one queued turn, so two
    /// follow-ups become two turns rather than one combined batch.
    pub fn claim(&self, next_turn: bool) -> Vec<crate::session::message::Message> {
        let mut claimed = self.take_queued_step();
        if !next_turn {
            return claimed;
        }
        let mut inbox = self.lock_inbox();
        if inbox.next_turn().is_empty() {
            return claimed;
        }
        let splice =
            crate::api::inbox::Splice::remove(crate::api::inbox::Target::NextTurn, 0, 1);
        if let Ok(previous) = inbox.apply(&splice)
            && let Some(message) = previous.next_turn().first().cloned()
        {
            drop(inbox);
            self.queue_splice(&splice, Some("claim"));
            self.note_inbox(InboxNotice::Claimed, "next-turn", 1);
            self.poke();
            claimed.push(message);
        }
        claimed
    }

    /// Takes the queued next-step messages, emptying that queue.
    pub fn take_queued_step(&self) -> Vec<crate::session::message::Message> {
        let taken = self.lock_inbox().take_step();
        if !taken.is_empty() {
            self.queue_splice(
                &crate::api::inbox::Splice::remove(
                    crate::api::inbox::Target::NextStep,
                    0,
                    taken.len(),
                ),
                Some("claim"),
            );
            self.note_inbox(InboxNotice::Claimed, "next-step", taken.len());
            self.poke();
        }
        taken
    }

    /// Cancels the current turn.
    ///
    /// `keep_inbox` decides whether queued input survives. Both behaviours are needed: a user
    /// interrupt usually wants to keep what they typed, while shutting down does not.
    pub fn cancel(&self, keep_inbox: bool) {
        self.cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
        if !keep_inbox {
            let mut inbox = self.lock_inbox();
            let turn = inbox.take_turn();
            let step = inbox.take_step();
            drop(inbox);
            if !turn.is_empty() {
                self.queue_splice(
                    &crate::api::inbox::Splice::remove(
                        crate::api::inbox::Target::NextTurn,
                        0,
                        turn.len(),
                    ),
                    Some("discard"),
                );
            }
            if !step.is_empty() {
                self.queue_splice(
                    &crate::api::inbox::Splice::remove(
                        crate::api::inbox::Target::NextStep,
                        0,
                        step.len(),
                    ),
                    Some("discard"),
                );
            }
            self.note_inbox(InboxNotice::Discarded, "next-turn", turn.len());
            self.note_inbox(InboxNotice::Discarded, "next-step", step.len());
            self.poke();
        }
    }

    /// Replaces the cancel token, for a new turn after a cancellation.
    ///
    /// A `CancellationToken` cannot be un-cancelled, so a fresh turn needs a fresh token. Making this
    /// explicit rather than hiding it in `cancel` keeps the state visible: a caller that forgets to
    /// reset starts every turn already cancelled. `&self` because the ACP session holds the agent
    /// in an `Arc` and still has to arm the next prompt after a cancel.
    pub fn reset_cancel(&self) {
        *self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            tokio_util::sync::CancellationToken::new();
    }

    fn lock_selection(&self) -> std::sync::MutexGuard<'_, ModelSelectionState> {
        self.selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_inbox(&self) -> std::sync::MutexGuard<'_, crate::api::inbox::Inbox> {
        self.inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Shared agent handle.
pub type AgentHandle = Arc<Agent>;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{Agent, AgentOptions, AgentSpec};
    use crate::core::agent_loop::AgentInboxInserted;
    use crate::core::events::{EventBus, Order, agent_scope};
    use crate::session::message::Message;
    use crate::util::brand::{MessageId, SessionId};

    #[test]
    fn an_inbox_edit_reaches_only_that_agents_scope() {
        let bus = Arc::new(EventBus::new());
        let own = Arc::new(AtomicU32::new(0));
        let sibling = Arc::new(AtomicU32::new(0));
        let own_hits = Arc::clone(&own);
        bus.on_scoped::<AgentInboxInserted, _>(
            "test",
            Order::Append,
            agent_scope("session-a"),
            move |_| {
                own_hits.fetch_add(1, Ordering::Relaxed);
            },
        );
        let sibling_hits = Arc::clone(&sibling);
        bus.on_scoped::<AgentInboxInserted, _>(
            "test",
            Order::Append,
            agent_scope("session-b"),
            move |_| {
                sibling_hits.fetch_add(1, Ordering::Relaxed);
            },
        );
        let mut seen = bus.observe(Some(vec![
            "agent/inbox/inserted",
            "agent/inbox/claimed",
            "agent/inbox/discarded",
        ]));
        let agent = Agent::new(AgentSpec::root(
            SessionId::new("session-a").expect("session"),
            AgentOptions::default(),
        ));
        agent.bind_bus(Arc::clone(&bus));
        agent.steer(Message::user(
            MessageId::new("msg-1").expect("message"),
            "later",
        ));
        let inserted = seen.try_recv().expect("inserted");
        assert_eq!(inserted.name, "agent/inbox/inserted");
        assert_eq!(inserted.args["target"], "next-step");
        assert_eq!(inserted.args["count"], 1);
        assert_eq!(own.load(Ordering::Relaxed), 1);
        assert_eq!(sibling.load(Ordering::Relaxed), 0);
        assert_eq!(agent.take_queued_step().len(), 1);
        let claimed = seen.try_recv().expect("claimed");
        assert_eq!(claimed.name, "agent/inbox/claimed");
        agent.followup(Message::user(
            MessageId::new("msg-2").expect("message"),
            "after",
        ));
        let _ = seen.try_recv().expect("followup");
        agent.cancel(false);
        let discarded = seen.try_recv().expect("discarded");
        assert_eq!(discarded.name, "agent/inbox/discarded");
        assert_eq!(discarded.args["target"], "next-turn");
    }
}
