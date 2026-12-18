//! `agentPresets.*`: the declarative capability sets a session may start from.
//!
//! # What upstream has
//!
//! `packages/preset/agent-preset-registry/src/index.ts` marks three methods:
//!
//! | Endpoint | Answers |
//! | --- | --- |
//! | `list` | every preset, each marked when it is the deployment default |
//! | `read` | one preset's declared composition, as YAML |
//! | `select` | binds a preset to a live agent |
//!
//! Upstream's presets are Cordis plugin lists: `read` dumps `record.config.plugins` through the
//! Loader's YAML dialect. **This build has no plugin tree**, so a preset here is a named set of tool
//! and model defaults rather than a plugin composition. That is the same substitution that makes
//! `pluginManager` a boundary, applied one layer up: the *shape* of the answer is upstream's, and the
//! content is what this substrate can express.
//!
//! # Ordering
//!
//! Upstream sorts by `order` with `Infinity` for a preset that declares none, then by id. That is
//! reproduced exactly, including the `None`-sorts-last part: a registry that put unordered presets
//! first would make every newly declared preset jump to the top of a picker.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry, SessionCatalog};
use crate::session::SessionEvent;
use crate::session::projection::{Projection, Seq};

/// Published after a session selects an agent preset.
pub struct PresetSelected;

impl crate::Event for PresetSelected {
    const NAME: &'static str = "agent-preset/selected";
    type Args = (String, String);
}

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "agentPresets";

/// The `agentPreset` projection the composer reads.
///
/// The published value is the preset id, or `null` before one is known. The log does not
/// carry `agent-preset/selected` yet. A blank session's `select` stores the id on the session
/// header and on the process-local board, and the projection outlets overlay that board.
pub struct AgentPresetProjection;

impl Projection for AgentPresetProjection {
    fn key(&self) -> &'static str {
        "agentPreset"
    }

    fn init(&self) -> Value {
        Value::Null
    }

    fn apply(&self, state: Value, _event: &crate::session::SessionEvent, _seq: Seq) -> Value {
        state
    }
}

/// One preset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preset {
    /// The identity a client selects.
    pub id: String,
    /// A display name, when one is declared.
    pub name: Option<String>,
    /// What it is for.
    pub description: Option<String>,
    /// Where it sorts. `None` sorts last, as upstream's `Infinity` does.
    pub order: Option<u32>,
    /// The composition, for `read`. This build's content: the tool names a session starts with.
    pub tools: Vec<String>,
    /// The model a session starts on, when the preset names one.
    pub model: Option<String>,
    /// Why this definition could not mount a dependency. Absent when the preset is usable.
    ///
    /// Upstream's roster includes the same field so a failed skill directory stays visible instead
    /// of disappearing from `agentPresets.list`.
    pub broken: Option<String>,
}

impl Preset {
    /// A preset with an id and nothing else.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: None,
            description: None,
            order: None,
            tools: Vec::new(),
            model: None,
            broken: None,
        }
    }

    /// Renders the roster row.
    fn to_row(&self, default_id: Option<&str>) -> Value {
        let mut row = json!({ "id": self.id });
        if let Some(name) = &self.name {
            row["name"] = json!(name);
        }
        if let Some(description) = &self.description {
            row["description"] = json!(description);
        }
        if let Some(order) = self.order {
            row["order"] = json!(order);
        }
        if let Some(broken) = &self.broken {
            row["broken"] = json!(broken);
        }
        // Upstream marks the default on the row rather than naming it once, so a client reading a
        // single row can tell without consulting another field.
        row["isDefault"] = json!(default_id == Some(self.id.as_str()));
        row
    }
}

/// The preset registry.
#[derive(Debug, Default)]
pub struct Registry {
    presets: BTreeMap<String, Preset>,
    default_id: Option<String>,
}

impl Registry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a preset, replacing any with the same id.
    pub fn insert(&mut self, preset: Preset) {
        if self.default_id.is_none() {
            // The first preset becomes the default, which is what upstream does when a deployment
            // names none: a roster with no default would leave every session unbound.
            self.default_id = Some(preset.id.clone());
        }
        self.presets.insert(preset.id.clone(), preset);
    }

    /// Names the default explicitly.
    pub fn set_default(&mut self, id: &str) {
        self.default_id = Some(id.to_owned());
    }

    /// Every preset, in upstream's order: `order` ascending with `None` last, then id.
    #[must_use]
    pub fn ordered(&self) -> Vec<&Preset> {
        let mut presets: Vec<&Preset> = self.presets.values().collect();
        presets.sort_by(|left, right| {
            // `u32::MAX` stands in for upstream's `Infinity`: a preset with no order sorts after
            // every preset that declared one, which is the behaviour a picker expects.
            let left_order = left.order.unwrap_or(u32::MAX);
            let right_order = right.order.unwrap_or(u32::MAX);
            left_order
                .cmp(&right_order)
                .then_with(|| left.id.cmp(&right.id))
        });
        presets
    }

    /// The default preset's id.
    #[must_use]
    pub fn default_id(&self) -> Option<&str> {
        self.default_id.as_deref()
    }

    /// One preset.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Preset> {
        self.presets.get(id)
    }
}

/// Renders one preset's composition for `read`.
///
/// Upstream answers YAML because its content *is* a plugin list dumped from the Loader's dialect.
/// This build has no plugin tree, so the content is a small JSON document describing what the preset
/// sets. A caller that only displays it needs no more; a caller that parsed upstream's YAML would
/// not find the same dialect here, which is stated rather than papered over.
fn composition(preset: &Preset) -> Value {
    let mut content = json!({
        "id": preset.id,
        "tools": preset.tools,
    });
    if let Some(model) = &preset.model {
        content["model"] = json!(model);
    }
    content
}

/// Registers `agentPresets.{list, read, select}`.
///
/// `select` binds the preset to one blank session in `catalog`. A session that has already
/// opened a turn keeps the composition its history was produced under.
pub fn register_agent_preset_methods(
    registry: &mut RemoteRegistry,
    presets: &Arc<Registry>,
    catalog: &Arc<dyn SessionCatalog>,
) {
    let listing = Arc::clone(presets);
    registry.register(NAMESPACE, "list", move |_call: RemoteCall| {
        let presets = Arc::clone(&listing);
        Box::pin(async move {
            let default_id = presets.default_id();
            Ok(json!({
                "presets": presets
                    .ordered()
                    .iter()
                    .map(|preset| preset.to_row(default_id))
                    .collect::<Vec<_>>(),
            }))
        })
    });

    let reading = Arc::clone(presets);
    registry.register(NAMESPACE, "read", move |call: RemoteCall| {
        let presets = Arc::clone(&reading);
        Box::pin(async move {
            let id = call
                .args
                .get("agentPreset")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "read".to_owned(),
                    message: "`agentPreset` is required".to_owned(),
                })?;
            // Upstream's `agent-preset/not-found`, which names the available ids so a caller with a
            // typo learns the set rather than only the miss.
            let Some(preset) = presets.get(id) else {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "read".to_owned(),
                    message: format!(
                        "unknown agent preset `{id}`; available: {}",
                        presets
                            .ordered()
                            .iter()
                            .map(|preset| preset.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                });
            };
            let mut value = json!({
                "agentPreset": preset.id,
                "content": composition(preset),
            });
            if let Some(name) = &preset.name {
                value["name"] = json!(name);
            }
            if let Some(description) = &preset.description {
                value["description"] = json!(description);
            }
            if let Some(broken) = &preset.broken {
                value["broken"] = json!(broken);
            }
            Ok(value)
        })
    });

    let selecting = Arc::clone(presets);
    let sessions = Arc::clone(catalog);
    registry.register(NAMESPACE, "select", move |call: RemoteCall| {
        let presets = Arc::clone(&selecting);
        let catalog = Arc::clone(&sessions);
        Box::pin(async move { select(&call.args, &presets, &catalog).await })
    });
}

/// Binds `agentPreset` to one blank session and returns that preset id.
async fn select(
    args: &Value,
    presets: &Registry,
    catalog: &Arc<dyn SessionCatalog>,
) -> Result<Value, RemoteError> {
    let id = args
        .get("agentPreset")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid("select", "`agentPreset` is required"))?;
    if presets.get(id).is_none() {
        return Err(invalid("select", format!("unknown agent preset `{id}`")));
    }
    let Some(session_id) = session_of(args) else {
        return Err(invalid(
            "select",
            "`agent` is required and must name a session",
        ));
    };
    let Some(record) = catalog.read(session_id).await else {
        return Err(RemoteError::Failed(format!(
            "session/not-found: no session named `{session_id}`"
        )));
    };
    if record
        .events
        .iter()
        .any(|event| matches!(event, SessionEvent::TurnStart { .. }))
    {
        return Err(invalid("select", "This session has already started"));
    }
    let mut header = catalog.session_header(session_id).unwrap_or_default();
    header.agent_preset = Some(id.to_owned());
    catalog.store_session_header(session_id, &header)?;
    remember(session_id, id);
    if let Some(bus) = crate::session::event_bus() {
        bus.emit::<PresetSelected>((session_id.to_owned(), id.to_owned()));
    }
    Ok(Value::String(id.to_owned()))
}

fn session_of(args: &Value) -> Option<&str> {
    if let Some(id) = args.get("sessionId").and_then(Value::as_str) {
        if !id.is_empty() {
            return Some(id);
        }
    }
    match args.get("agent") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
        Some(value) => value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                value
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
            }),
        None => None,
    }
}

fn invalid(method: &str, message: impl Into<String>) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: message.into(),
    }
}

fn board() -> &'static Mutex<BTreeMap<String, String>> {
    static BOARD: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    BOARD.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn board_guard() -> std::sync::MutexGuard<'static, BTreeMap<String, String>> {
    board().lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wakes projection streams after a session's selected preset changes.
pub fn changes() -> Arc<Notify> {
    static CHANGES: OnceLock<Arc<Notify>> = OnceLock::new();
    Arc::clone(CHANGES.get_or_init(|| Arc::new(Notify::new())))
}

/// Records the preset a session's open projection should show.
pub fn remember(session_id: &str, preset: &str) {
    let mut guard = board_guard();
    if guard
        .get(session_id)
        .is_some_and(|current| current == preset)
    {
        return;
    }
    guard.insert(session_id.to_owned(), preset.to_owned());
    drop(guard);
    changes().notify_waiters();
}

/// Removes one session's selected preset.
pub fn forget(session_id: &str) {
    if board_guard().remove(session_id).is_some() {
        changes().notify_waiters();
    }
}

/// The preset selected for one session during this process.
#[must_use]
pub fn selected(session_id: &str) -> Option<String> {
    board_guard().get(session_id).cloned()
}

/// The presets a deployment gets when it configures none.
///
/// One, named `default`, carrying no tools and no model: a session that starts from it gets whatever
/// the deployment's own defaults are. An empty registry would leave `list` answering nothing, which
/// a picker cannot show.
#[must_use]
pub fn default_registry() -> Arc<Registry> {
    let mut presets = Registry::new();
    let mut preset = Preset::new("default");
    preset.name = Some("Default".to_owned());
    preset.description = Some("The deployment's own tool and model defaults.".to_owned());
    preset.order = Some(0);
    presets.insert(preset);
    Arc::new(presets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(id: &str, order: Option<u32>) -> Preset {
        let mut preset = Preset::new(id);
        preset.order = order;
        preset
    }

    #[test]
    fn an_unordered_preset_sorts_last() {
        // Upstream's `Infinity`: a preset that declares no order must not jump to the top of a
        // picker just because it was added.
        let mut registry = Registry::new();
        registry.insert(preset("z-last", None));
        registry.insert(preset("b-first", Some(1)));
        registry.insert(preset("a-second", Some(2)));
        let ids: Vec<&str> = registry.ordered().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["b-first", "a-second", "z-last"]);
    }

    #[test]
    fn equal_orders_fall_back_to_the_id() {
        let mut registry = Registry::new();
        registry.insert(preset("beta", Some(1)));
        registry.insert(preset("alpha", Some(1)));
        let ids: Vec<&str> = registry.ordered().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "beta"]);
    }

    #[test]
    fn the_first_preset_becomes_the_default() {
        // A roster with no default would leave every session unbound.
        let mut registry = Registry::new();
        registry.insert(preset("only", None));
        assert_eq!(registry.default_id(), Some("only"));
    }

    #[test]
    fn a_broken_skill_directory_is_visible_on_the_roster_row() {
        let mut preset = Preset::new("standard");
        assert!(preset.to_row(None).get("broken").is_none());
        preset.broken =
            Some("skill directory unresolved: @deepseek-ai/dsh-agent-preset/skills".to_owned());
        assert_eq!(
            preset.to_row(None)["broken"],
            json!("skill directory unresolved: @deepseek-ai/dsh-agent-preset/skills")
        );
    }

    #[test]
    fn a_row_marks_the_default_rather_than_naming_it_once() {
        // A client reading one row must be able to tell without consulting another field.
        let registry = default_registry();
        let row = registry.ordered()[0].to_row(registry.default_id());
        assert_eq!(row["isDefault"], json!(true));
    }

    #[test]
    fn the_default_registry_is_not_empty() {
        // An empty one would leave `list` answering nothing, which a picker cannot show.
        assert!(!default_registry().ordered().is_empty());
    }

    #[tokio::test]
    async fn select_binds_a_blank_session_and_refuses_a_started_one() {
        let catalog = MemCatalog::new();
        catalog.insert("preset-blank", Vec::new());
        catalog.insert("preset-started", vec![SessionEvent::TurnStart { turn: 1 }]);
        let shared: Arc<dyn SessionCatalog> = Arc::new(catalog);
        let mut presets = Registry::new();
        presets.insert(Preset::new("reviewer"));
        let mut remote = RemoteRegistry::new();
        register_agent_preset_methods(&mut remote, &Arc::new(presets), &shared);
        forget("preset-blank");
        forget("preset-started");

        let bound = remote
            .dispatch(
                NAMESPACE,
                "select",
                call(json!({
                    "agent": "preset-blank",
                    "agentPreset": "reviewer",
                })),
            )
            .await
            .expect("bound");
        assert_eq!(bound, json!("reviewer"));
        assert_eq!(selected("preset-blank").as_deref(), Some("reviewer"));
        assert_eq!(
            shared
                .session_header("preset-blank")
                .and_then(|header| header.agent_preset)
                .as_deref(),
            Some("reviewer")
        );

        let started = remote
            .dispatch(
                NAMESPACE,
                "select",
                call(json!({
                    "sessionId": "preset-started",
                    "agentPreset": "reviewer",
                })),
            )
            .await
            .expect_err("started");
        assert!(started.to_string().contains("already started"), "{started}");

        let unknown = remote
            .dispatch(
                NAMESPACE,
                "select",
                call(json!({
                    "agent": "preset-blank",
                    "agentPreset": "missing",
                })),
            )
            .await
            .expect_err("unknown");
        assert!(unknown.to_string().contains("unknown"), "{unknown}");

        forget("preset-blank");
        forget("preset-started");
    }

    fn call(args: Value) -> RemoteCall {
        RemoteCall {
            args,
            peer: "test".to_owned(),
        }
    }

    struct MemCatalog {
        events: Mutex<BTreeMap<String, Vec<SessionEvent>>>,
        headers: Mutex<BTreeMap<String, crate::api::remote::SessionHeaderMeta>>,
    }

    impl MemCatalog {
        fn new() -> Self {
            Self {
                events: Mutex::new(BTreeMap::new()),
                headers: Mutex::new(BTreeMap::new()),
            }
        }

        fn insert(&self, id: &str, events: Vec<SessionEvent>) {
            self.events
                .lock()
                .expect("events")
                .insert(id.to_owned(), events);
        }
    }

    impl SessionCatalog for MemCatalog {
        fn list(&self) -> crate::BoxFut<Vec<crate::api::remote::SessionRecord>> {
            let records = self
                .events
                .lock()
                .expect("events")
                .iter()
                .map(|(id, events)| session_record(id, events.clone()))
                .collect();
            Box::pin(async move { records })
        }

        fn read(&self, id: &str) -> crate::BoxFut<Option<crate::api::remote::SessionRecord>> {
            let found = self
                .events
                .lock()
                .expect("events")
                .get(id)
                .map(|events| session_record(id, events.clone()));
            Box::pin(async move { found })
        }

        fn create(
            &self,
            id: &str,
        ) -> crate::BoxFut<Result<crate::api::remote::SessionRecord, RemoteError>> {
            let record = session_record(id, Vec::new());
            self.events
                .lock()
                .expect("events")
                .insert(id.to_owned(), Vec::new());
            Box::pin(async move { Ok(record) })
        }

        fn session_header(&self, id: &str) -> Option<crate::api::remote::SessionHeaderMeta> {
            self.headers.lock().expect("headers").get(id).cloned()
        }

        fn store_session_header(
            &self,
            id: &str,
            header: &crate::api::remote::SessionHeaderMeta,
        ) -> Result<(), RemoteError> {
            self.headers
                .lock()
                .expect("headers")
                .insert(id.to_owned(), header.clone());
            Ok(())
        }
    }

    fn session_record(id: &str, events: Vec<SessionEvent>) -> crate::api::remote::SessionRecord {
        crate::api::remote::SessionRecord {
            id: id.to_owned(),
            updated_at: 0,
            blank: events.is_empty(),
            events,
        }
    }
}
