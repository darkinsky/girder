//! `schemastery`, reduced to the part a backend actually needs: validating a value against a
//! declared schema.
//!
//! Upstream `vendor/schemastery` is 962 lines and it is two things at once. One half validates data
//! — types, nesting, ranges, defaults, the volatile-field rule. The other half describes a form: the
//! `hidden`/`collapse`/`disabled`/`role`/`comment` builders, the badge list, `toString` emitting a
//! compact literal for a settings UI. This crate ports the validation half; it has no settings
//! form to describe.
//!
//! # What is ported
//!
//! The resolution semantics, because they are what a caller means by "valid":
//!
//! - A **missing** value falls back to the schema's default; a required schema with no default
//!   refuses instead. `null` and `undefined` both count as missing, which is upstream's
//!   `isNullable`.
//! - A **default inside an intersect** is looked up by walking the intersect's parts, because the
//!   default may live on one of them rather than on the intersect itself.
//! - `loose` means a failing schema yields its default instead of an error, which is how an
//!   optional section degrades.
//! - A value must match the declared `type`, and the primitive types carry their own range checks.
//!
//! # What is deliberately not ported
//!
//! - Every UI builder (`hidden`, `collapse`, `disabled`, `role`, `link`, `comment`, `description`,
//!   `badges`, `deprecated`, `experimental`, `simplify`, `toString`). They produce metadata for a
//!   form, and nothing here renders one.
//! - `refs`/`uid`: upstream lets a schema be a graph of shared nodes so a UI can reuse one
//!   sub-schema. A tree is enough for validation, and a cycle in a tree cannot be expressed.
//! - The `~standard` validator interface (a JS ecosystem convention) and `Volatile`, which is a
//!   proxy that writes back through a getter — a React-shaped idea with no counterpart here.
//! - `Schema.extend`, the escape hatch for third-party types. Adding a type means adding a variant
//!   here, which is the point of a closed set.

use serde_json::{Map, Value};

/// One declared schema.
///
/// Upstream's `Schema` is a callable function carrying an options object, so a schema and its
/// constraints share one mutable record. A struct with an explicit constraint set says the same
/// thing in a shape the compiler can check.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    /// What shape the value must have.
    pub kind: Kind,
    /// Whether an absent value is an error rather than a default.
    pub required: bool,
    /// The value to substitute when the input is absent.
    pub default: Option<Value>,
    /// Substitutes `default` for a *failing* value instead of reporting the failure.
    pub loose: bool,
    /// Rejects a string that does not match, or a number/array outside `min..=max`.
    pub min: Option<f64>,
    /// Upper bound for the same three kinds.
    pub max: Option<f64>,
}

/// The shape a schema declares.
///
/// Named `Kind` rather than `Type` because `Type` is a Rust keyword-adjacent word in this crate's
/// vocabulary (every branded id has a "type"), and because these are the shapes the resolver
/// branches on, not a Rust type.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// Any value, including absent.
    Any,
    /// No value is ever valid.
    Never,
    /// A string.
    String,
    /// A number (integer or float; JSON has one numeric type).
    Number,
    /// A number that must be a non-negative integer.
    Natural,
    /// A number in `0.0..=1.0`.
    Percent,
    /// A boolean.
    Boolean,
    /// Exactly this value.
    Const(Value),
    /// An object whose keys are declared; `None` means "any extra key is allowed".
    Dict {
        /// The declared entries.
        entries: Vec<(String, Schema)>,
        /// Whether a key not in `entries` is refused.
        closed: bool,
    },
    /// A sequence whose members all match `inner`.
    Array(Box<Schema>),
    /// An object with **undeclared** keys, every value matching `inner` — upstream `Schema.dict`.
    ///
    /// Distinct from [`Kind::Dict`], which declares its entries: a record says "any key, this kind
    /// of value" and a dict says "these keys". Upstream spells them `dict` and `object`
    /// respectively, which is the one place its vocabulary inverts this module's.
    Record(Box<Schema>),
    /// A fixed-length sequence, one schema per position.
    Tuple(Vec<Schema>),
    /// One of several schemas, first match wins.
    Union(Vec<Schema>),
    /// Every schema must match.
    Intersect(Vec<Schema>),
    /// Any JSON value that is an array.
    List,
}

impl Schema {
    /// A schema of one kind with no constraints.
    #[must_use]
    pub fn of(kind: Kind) -> Self {
        Self {
            kind,
            required: false,
            default: None,
            loose: false,
            min: None,
            max: None,
        }
    }

    /// An unconstrained string.
    #[must_use]
    pub fn string() -> Self {
        Self::of(Kind::String)
    }

    /// An unconstrained number.
    #[must_use]
    pub fn number() -> Self {
        Self::of(Kind::Number)
    }

    /// A non-negative integer.
    #[must_use]
    pub fn natural() -> Self {
        Self::of(Kind::Natural)
    }

    /// A boolean.
    #[must_use]
    pub fn boolean() -> Self {
        Self::of(Kind::Boolean)
    }

    /// Any value.
    #[must_use]
    pub fn any() -> Self {
        Self::of(Kind::Any)
    }

    /// Exactly one value.
    #[must_use]
    pub fn constant(value: Value) -> Self {
        Self::of(Kind::Const(value))
    }

    /// An object with declared entries.
    #[must_use]
    pub fn dict(entries: impl IntoIterator<Item = (impl Into<String>, Schema)>) -> Self {
        Self::of(Kind::Dict {
            entries: entries
                .into_iter()
                .map(|(key, schema)| (key.into(), schema))
                .collect(),
            closed: false,
        })
    }

    /// An array whose members all match `inner`.
    #[must_use]
    pub fn array(inner: Schema) -> Self {
        Self::of(Kind::Array(Box::new(inner)))
    }

    /// A fixed-length sequence.
    #[must_use]
    pub fn tuple(items: impl IntoIterator<Item = Schema>) -> Self {
        Self::of(Kind::Tuple(items.into_iter().collect()))
    }

    /// An object with undeclared keys, every value matching `inner` — upstream `Schema.dict`.
    #[must_use]
    pub fn record(inner: Schema) -> Self {
        Self::of(Kind::Record(Box::new(inner)))
    }

    /// One of several schemas.
    #[must_use]
    pub fn union(items: impl IntoIterator<Item = Schema>) -> Self {
        Self::of(Kind::Union(items.into_iter().collect()))
    }

    /// Every schema must match.
    #[must_use]
    pub fn intersect(items: impl IntoIterator<Item = Schema>) -> Self {
        Self::of(Kind::Intersect(items.into_iter().collect()))
    }

    /// Marks the value as required, so an absent one is an error.
    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Supplies the value to use when the input is absent.
    #[must_use]
    pub fn with_default(mut self, value: Value) -> Self {
        self.default = Some(value);
        self
    }

    /// Substitutes the default for a failing value instead of reporting the failure.
    #[must_use]
    pub fn loose(mut self) -> Self {
        self.loose = true;
        self
    }

    /// Sets the lower bound (string length, number value, or array length).
    #[must_use]
    pub fn min(mut self, bound: f64) -> Self {
        self.min = Some(bound);
        self
    }

    /// Sets the upper bound.
    #[must_use]
    pub fn max(mut self, bound: f64) -> Self {
        self.max = Some(bound);
        self
    }

    /// Refuses an undeclared key.
    #[must_use]
    pub fn closed(mut self) -> Self {
        if let Kind::Dict { closed, .. } = &mut self.kind {
            *closed = true;
        }
        self
    }
}

/// Why a value was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    /// The dotted path to the offending node, `""` for the root.
    pub path: String,
    /// What was wrong, phrased so a person can act on it.
    pub message: String,
}

impl ValidationError {
    /// A failure at `path`.
    #[must_use]
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.is_empty() {
            write!(formatter, "{}", self.message)
        } else {
            write!(formatter, "{}: {}", self.path, self.message)
        }
    }
}

impl std::error::Error for ValidationError {}

/// Resolves `value` against `schema`, returning the value to use.
///
/// This is upstream's `Schema.resolve(data, schema)[0]`: the returned value is not always the input,
/// because an absent one may be replaced by a default and a loose schema may replace a failing one.
///
/// # Errors
///
/// [`ValidationError`] naming the path and the reason, when the value does not satisfy the schema
/// and the schema is not `loose`.
pub fn resolve(value: &Value, schema: &Schema) -> Result<Value, ValidationError> {
    resolve_at(value, schema, "")
}

/// Resolves at a known path, so a nested failure names where it happened.
fn resolve_at(value: &Value, schema: &Schema, path: &str) -> Result<Value, ValidationError> {
    // A loose schema reports its default for any failure, so the work is done once and the answer
    // replaced. Upstream does this with a `try`/`catch` around the resolver; the effect is the same
    // and the shape here says so directly.
    let attempt = || resolve_strict(value, schema, path);
    match attempt() {
        Ok(resolved) => Ok(resolved),
        Err(_error) if schema.loose => Ok(schema.default.clone().unwrap_or(Value::Null)),
        Err(error) => Err(error),
    }
}

/// Resolves without consulting `loose`.
fn resolve_strict(value: &Value, schema: &Schema, path: &str) -> Result<Value, ValidationError> {
    // `Never` is checked before the absence rule: "no value is acceptable" has to include *no*
    // value, or a `Never` field would quietly accept an omitted one.
    if matches!(schema.kind, Kind::Never) {
        return Err(ValidationError::new(path, "no value is acceptable"));
    }
    // Absence next: an absent value is a default or an error, never a type mismatch.
    //
    // A union is the exception: it has to see the absence, because one of its parts may carry the
    // default that makes an absent input meaningful. The absence rule above would answer `null`
    // before the scan ever began, which is why `union([required, with_default])` resolved to `null`
    // instead of the default -- a case this module's own test caught.
    if matches!(value, Value::Null) && !matches!(schema.kind, Kind::Union(_)) {
        return match (&schema.default, schema.required) {
            (Some(default), _) => Ok(default.clone()),
            (None, true) => Err(ValidationError::new(path, "missing required value")),
            // An absent, optional, defaultless value stays absent. Upstream returns `data`, which is
            // `null` here; `Value::Null` round-trips to an omitted key at the JSON layer.
            (None, false) => Ok(Value::Null),
        };
    }

    match &schema.kind {
        Kind::Any => Ok(value.clone()),
        Kind::Never => Err(ValidationError::new(path, "no value is acceptable")),
        Kind::Const(expected) => {
            if value == expected {
                Ok(value.clone())
            } else {
                Err(ValidationError::new(
                    path,
                    format!("must be {expected}, got {value}"),
                ))
            }
        }
        Kind::String
        | Kind::Number
        | Kind::Natural
        | Kind::Percent
        | Kind::Boolean
        | Kind::List => resolve_scalar(value, schema, path),
        Kind::Array(_) | Kind::Tuple(_) | Kind::Dict { .. } | Kind::Record(_) => {
            resolve_container(value, schema, path)
        }
        Kind::Union(parts) => resolve_composed(value, parts, path, true),
        Kind::Intersect(parts) => resolve_composed(value, parts, path, false),
    }
}

/// Joins a path with one segment.
fn join(path: &str, segment: &str) -> String {
    if path.is_empty() {
        segment.to_owned()
    } else {
        format!("{path}.{segment}")
    }
}

/// Enforces `min`/`max` on a measurement.
fn check_bounds(
    path: &str,
    measured: f64,
    schema: &Schema,
    label: &str,
) -> Result<(), ValidationError> {
    if let Some(min) = schema.min
        && measured < min
    {
        return Err(ValidationError::new(
            path,
            format!("{label} must be at least {min}, got {measured}"),
        ));
    }
    if let Some(max) = schema.max
        && measured > max
    {
        return Err(ValidationError::new(
            path,
            format!("{label} must be at most {max}, got {measured}"),
        ));
    }
    Ok(())
}

/// Resolves the arms that inspect one value without recursing.
fn resolve_scalar(value: &Value, schema: &Schema, path: &str) -> Result<Value, ValidationError> {
    match &schema.kind {
        Kind::String => {
            let Some(text) = value.as_str() else {
                return Err(ValidationError::new(path, "must be a string"));
            };
            // Character count, not byte count: a bound of 3 must accept a three-character Chinese
            // string, and bytes would refuse it.
            check_bounds(path, char_count(text), schema, "string length")?;
            Ok(value.clone())
        }
        Kind::Number => {
            let Some(number) = value.as_f64() else {
                return Err(ValidationError::new(path, "must be a number"));
            };
            check_bounds(path, number, schema, "number")?;
            Ok(value.clone())
        }
        Kind::Natural => {
            let Some(number) = value.as_f64() else {
                return Err(ValidationError::new(path, "must be a number"));
            };
            // `1.0` counts: JSON does not distinguish it from `1`, so the test is on the value
            // rather than on the representation.
            if number < 0.0 || number.fract() != 0.0 {
                return Err(ValidationError::new(
                    path,
                    format!("must be a non-negative integer, got {number}"),
                ));
            }
            check_bounds(path, number, schema, "number")?;
            Ok(value.clone())
        }
        Kind::Percent => {
            let Some(number) = value.as_f64() else {
                return Err(ValidationError::new(path, "must be a number"));
            };
            check_bounds(path, number, schema, "number")?;
            if !(0.0..=1.0).contains(&number) {
                return Err(ValidationError::new(
                    path,
                    format!("must be between 0 and 1, got {number}"),
                ));
            }
            Ok(value.clone())
        }
        Kind::Boolean => {
            if value.is_boolean() {
                Ok(value.clone())
            } else {
                Err(ValidationError::new(path, "must be a boolean"))
            }
        }
        Kind::List => {
            if value.is_array() {
                Ok(value.clone())
            } else {
                Err(ValidationError::new(path, "must be an array"))
            }
        }
        // The container arms never reach here; `resolve_strict` routes them to
        // `resolve_container`. The arm exists so adding a kind to one match and not the other is a
        // compile error rather than a silent pass-through.
        other => Err(ValidationError::new(
            path,
            format!("{other:?} is not a scalar"),
        )),
    }
}

/// Counts characters without going through `f64` first.
///
/// `len() as f64` loses precision past 2^52 and tripped `cast_precision_loss`; a bound is a small
/// number, so clamping is honest rather than lossy.
#[allow(
    clippy::cast_precision_loss,
    reason = "a length past 2^52 cannot be realised in memory, so this cast is exact for every value that can reach it"
)]
fn size_of(count: usize) -> f64 {
    count as f64
}

fn char_count(text: &str) -> f64 {
    size_of(text.chars().count())
}

/// Resolves the arms that recurse into a value's members.
fn resolve_container(value: &Value, schema: &Schema, path: &str) -> Result<Value, ValidationError> {
    // The arms are moved verbatim from the dispatcher, which routes here so it stays within its
    // length budget. `schema` carries the bounds they read.
    match &schema.kind {
        Kind::Array(inner) => {
            let Some(items) = value.as_array() else {
                return Err(ValidationError::new(path, "must be an array"));
            };
            check_bounds(path, size_of(items.len()), schema, "array length")?;
            let mut resolved = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let at = join(path, &index.to_string());
                resolved.push(resolve_at(item, inner, &at)?);
            }
            Ok(Value::Array(resolved))
        }
        Kind::Tuple(parts) => {
            let Some(items) = value.as_array() else {
                return Err(ValidationError::new(path, "must be an array"));
            };
            if items.len() != parts.len() {
                return Err(ValidationError::new(
                    path,
                    format!("must have {} items, got {}", parts.len(), items.len()),
                ));
            }
            let mut resolved = Vec::with_capacity(items.len());
            for (index, (item, part)) in items.iter().zip(parts).enumerate() {
                let at = join(path, &index.to_string());
                resolved.push(resolve_at(item, part, &at)?);
            }
            Ok(Value::Array(resolved))
        }
        Kind::Record(inner) => {
            let Some(object) = value.as_object() else {
                return Err(ValidationError::new(path, "must be an object"));
            };
            // Every key is undeclared by construction, so there is no "extra key" case and nothing
            // to close over: a record's contract is about the *values*. A resolved `null` is kept
            // here rather than dropped, because in a record an absent key and a key whose value
            // resolved away are the same key the caller wrote.
            let mut resolved = Map::new();
            for (key, item) in object {
                let at = join(path, key);
                resolved.insert(key.clone(), resolve_at(item, inner, &at)?);
            }
            Ok(Value::Object(resolved))
        }
        Kind::Dict { entries, closed } => {
            let Some(object) = value.as_object() else {
                return Err(ValidationError::new(path, "must be an object"));
            };
            let mut resolved = Map::new();
            for (key, entry) in entries {
                let at = join(path, key);
                let incoming = object.get(key).cloned().unwrap_or(Value::Null);
                let value = resolve_at(&incoming, entry, &at)?;
                // A resolved `null` means "this entry is absent": writing it back would turn an
                // omitted optional into an explicit null, which a reader cannot tell from a value.
                if !value.is_null() || entry.required {
                    resolved.insert(key.clone(), value);
                }
            }
            if !closed {
                // An undeclared key passes through unchanged, which is what "open object" means.
                for (key, value) in object {
                    if !entries.iter().any(|(declared, _)| declared == key) {
                        resolved.insert(key.clone(), value.clone());
                    }
                }
            } else if let Some(extra) = object.keys().find(|key| {
                !entries
                    .iter()
                    .any(|(declared, _)| declared.as_str() == key.as_str())
            }) {
                return Err(ValidationError::new(
                    join(path, extra),
                    "is not a declared key",
                ));
            }
            Ok(Value::Object(resolved))
        }
        // The scalar and composition arms never reach here.
        other => Err(ValidationError::new(
            path,
            format!("{other:?} is not a container"),
        )),
    }
}

/// Resolves the composition arms (`union`, `intersect`).
///
/// These are not containers: they recurse over *schemas* rather than over the value's members, which
/// is why they re-enter [`resolve_at`] with a part instead of walking the value.
fn resolve_composed(
    value: &Value,
    parts: &[Schema],
    path: &str,
    union: bool,
) -> Result<Value, ValidationError> {
    if union {
        let mut accepted = None;
        for part in parts {
            if let Ok(resolved) = resolve_at(value, part, path) {
                if value.is_null() && resolved.is_null() {
                    accepted.get_or_insert(Value::Null);
                    continue;
                }
                return Ok(resolved);
            }
        }
        return accepted.ok_or_else(|| {
            ValidationError::new(
                path,
                format!("matches none of {} alternatives", parts.len()),
            )
        });
    }
    let mut current = value.clone();
    for part in parts {
        current = resolve_at(&current, part, path)?;
    }
    Ok(current)
}

// ============================================================================================
// The serialized form
// ============================================================================================
//
// Upstream's `Schema` serializes to `{ uid, refs }`: a **graph** of nodes keyed by number, with
// `uid` naming the root. The graph exists so a settings UI can share one sub-schema between two
// places, which the module header says is deliberately not modelled here — a tree is enough to
// validate with.
//
// But the serialized form is what this crate already *produces*: `settings::rpc`'s
// `schema_for_namespace` emits exactly these documents so `settings.describe` can hand a browser
// the schema it rehydrates. Nothing read them back, so nothing validated against them. Reading one
// into a [`Schema`] is what closes that: the schema a client is told to obey becomes the schema a
// write is checked against, from one document rather than two declarations that can drift.
//
// A shared node is *expanded* at each use. That is the tree the validator needs and it is why the
// expansion must refuse a cycle rather than follow it: a graph that refers to itself describes an
// infinitely deep value, and expanding it does not terminate.

/// Why a serialized schema could not be read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SchemaReadError {
    /// The document is not `{ uid, refs }`.
    #[error("not a serialized schema: {reason}")]
    Malformed {
        /// What was wrong.
        reason: String,
    },

    /// A node referred to a uid that `refs` does not hold.
    #[error("schema node {uid} is not in `refs`")]
    UnknownNode {
        /// The missing uid.
        uid: u64,
    },

    /// A node reaches itself.
    #[error("schema node {uid} refers to itself; a cyclic schema describes no finite value")]
    Cyclic {
        /// The uid the cycle closes on.
        uid: u64,
    },

    /// A node declared a `type` this port has no shape for.
    #[error("unsupported schema node type \"{declared}\" at node {uid}")]
    UnsupportedType {
        /// What the node declared.
        declared: String,
        /// Where it was.
        uid: u64,
    },
}

impl SchemaReadError {
    fn malformed(reason: impl Into<String>) -> Self {
        Self::Malformed {
            reason: reason.into(),
        }
    }
}

/// Reads a serialized `{ uid, refs }` schema document into a [`Schema`].
///
/// # What each upstream node type becomes
///
/// | serialized `type` | here | note |
/// |---|---|---|
/// | `any`, `never` | [`Kind::Any`], [`Kind::Never`] | |
/// | `string`, `number`, `boolean` | the matching scalar | `meta.step == 1` promotes a number to [`Kind::Natural`] |
/// | `const` | [`Kind::Const`] | takes the node's `value` |
/// | `object` | [`Kind::Dict`] | declared entries, **open**: upstream's object admits undeclared keys |
/// | `dict` | [`Kind::Record`] | undeclared keys, `inner` for every value |
/// | `array` | [`Kind::Array`] | |
/// | `tuple` | [`Kind::Tuple`] | |
/// | `union`, `intersect` | the matching composite | |
///
/// `meta.required`, `meta.default`, `meta.min` and `meta.max` map onto the matching [`Schema`]
/// fields. Every other `meta` key — `role`, `hidden`, `comment`, the badge list — is **ignored**
/// rather than refused: they describe a form, and the module header already says this port has no
/// form to describe. Refusing them would make a schema unreadable for carrying presentation.
///
/// `sKey` (the key schema of a `dict`) is also ignored: the keys of a settings record are strings
/// by construction, and a key schema that refused one would reject a value a browser already wrote.
///
/// # Errors
///
/// [`SchemaReadError`] naming the node: a missing `refs` entry, a cycle, an unreadable shape, or a
/// `type` with no counterpart here.
pub fn read_serialized(document: &Value) -> Result<Schema, SchemaReadError> {
    let Some(object) = document.as_object() else {
        return Err(SchemaReadError::malformed("the document is not an object"));
    };
    let Some(refs) = object.get("refs").and_then(Value::as_object) else {
        return Err(SchemaReadError::malformed(
            "`refs` is missing or not an object",
        ));
    };
    let Some(uid) = object.get("uid").and_then(Value::as_u64) else {
        return Err(SchemaReadError::malformed(
            "`uid` is missing or not a number",
        ));
    };
    expand(uid, refs, &mut Vec::new())
}

/// Expands one node, with `open` holding the uids currently being expanded so a cycle is caught.
///
/// A `Vec` rather than a set: the chains are a handful of nodes deep, and the vector is also the
/// evidence — the uid a cycle closes on is the one already in it.
fn expand(
    uid: u64,
    refs: &Map<String, Value>,
    open: &mut Vec<u64>,
) -> Result<Schema, SchemaReadError> {
    if open.contains(&uid) {
        return Err(SchemaReadError::Cyclic { uid });
    }
    let Some(node) = refs.get(&uid.to_string()).and_then(Value::as_object) else {
        return Err(SchemaReadError::UnknownNode { uid });
    };
    open.push(uid);
    let expanded = expand_node(uid, node, refs, open);
    open.pop();
    expanded
}

/// The body of [`expand`], split so the `open` bookkeeping has one exit.
fn expand_node(
    uid: u64,
    node: &Map<String, Value>,
    refs: &Map<String, Value>,
    open: &mut Vec<u64>,
) -> Result<Schema, SchemaReadError> {
    let declared = node.get("type").and_then(Value::as_str).unwrap_or("");
    let meta = node.get("meta").and_then(Value::as_object);
    let number_meta = |key: &str| meta.and_then(|meta| meta.get(key)).and_then(Value::as_f64);
    let step = number_meta("step");

    let kind = match declared {
        "any" => Kind::Any,
        "never" => Kind::Never,
        "string" => Kind::String,
        "boolean" => Kind::Boolean,
        // Upstream has one numeric node and spells "integer" as a step of exactly one. A step of
        // anything else is a UI increment, not a type, so only the integral case changes the kind.
        "number" if step == Some(1.0) => Kind::Natural,
        "number" => Kind::Number,
        "const" => Kind::Const(node.get("value").cloned().unwrap_or(Value::Null)),
        "object" => {
            let declared_entries = node.get("dict").and_then(Value::as_object);
            let mut entries = Vec::new();
            if let Some(declared_entries) = declared_entries {
                for (key, child) in declared_entries {
                    let Some(child) = child.as_u64() else {
                        return Err(SchemaReadError::malformed(format!(
                            "node {uid} entry \"{key}\" is not a uid"
                        )));
                    };
                    entries.push((key.clone(), expand(child, refs, open)?));
                }
            }
            // Open, because upstream's `object` admits undeclared keys: a settings section that
            // closed them would refuse a key a newer client writes, which is the opposite of what
            // a forward-compatible settings surface needs.
            Kind::Dict {
                entries,
                closed: false,
            }
        }
        "dict" => Kind::Record(Box::new(expand(inner_uid(uid, node)?, refs, open)?)),
        "array" => Kind::Array(Box::new(expand(inner_uid(uid, node)?, refs, open)?)),
        "tuple" => Kind::Tuple(expand_list(uid, node, refs, open)?),
        "union" => Kind::Union(expand_list(uid, node, refs, open)?),
        "intersect" => Kind::Intersect(expand_list(uid, node, refs, open)?),
        other => {
            return Err(SchemaReadError::UnsupportedType {
                declared: other.to_owned(),
                uid,
            });
        }
    };

    Ok(Schema {
        kind,
        required: meta
            .and_then(|meta| meta.get("required"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        default: meta.and_then(|meta| meta.get("default")).cloned(),
        // `loose` has no serialized spelling upstream: it is a builder flag, not a wire field.
        loose: false,
        min: number_meta("min"),
        max: number_meta("max"),
    })
}

/// The `inner` uid of a node that wraps exactly one child.
fn inner_uid(uid: u64, node: &Map<String, Value>) -> Result<u64, SchemaReadError> {
    node.get("inner")
        .and_then(Value::as_u64)
        .ok_or_else(|| SchemaReadError::malformed(format!("node {uid} has no `inner` uid")))
}

/// The expanded members of a node whose `list` is a uid array.
fn expand_list(
    uid: u64,
    node: &Map<String, Value>,
    refs: &Map<String, Value>,
    open: &mut Vec<u64>,
) -> Result<Vec<Schema>, SchemaReadError> {
    let Some(list) = node.get("list").and_then(Value::as_array) else {
        return Err(SchemaReadError::malformed(format!(
            "node {uid} has no `list` of uids"
        )));
    };
    let mut parts = Vec::with_capacity(list.len());
    for member in list {
        let Some(member) = member.as_u64() else {
            return Err(SchemaReadError::malformed(format!(
                "node {uid} lists a member that is not a uid"
            )));
        };
        parts.push(expand(member, refs, open)?);
    }
    Ok(parts)
}

/// Layered namespace schema registry for settings documents (aligns with upstream `packages/settings/settings`).
///
/// Plugins declare one [`Schema`] per `SettingsNamespace`. Resolving a namespace validates user
/// overrides against that schema and fills omitted fields with their declared defaults.
#[derive(Clone, Debug, Default)]
pub struct SettingsSchemaRegistry {
    namespaces: std::collections::BTreeMap<String, Schema>,
}

impl SettingsSchemaRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces the schema for `namespace`.
    pub fn register_namespace(&mut self, namespace: impl Into<String>, schema: Schema) {
        self.namespaces.insert(namespace.into(), schema);
    }

    /// Unregisters a namespace schema (used on plugin Scope disposal).
    pub fn unregister_namespace(&mut self, namespace: &str) -> Option<Schema> {
        self.namespaces.remove(namespace)
    }

    /// Lists all registered namespaces in deterministic order.
    #[must_use]
    pub fn namespaces(&self) -> Vec<&str> {
        self.namespaces.keys().map(String::as_str).collect()
    }

    /// Resolves `raw` against the registered schema for `namespace`, merging defaults and validating types.
    ///
    /// If `namespace` has no registered schema, returns `raw` unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError`] when `raw` violates the namespace's schema.
    pub fn resolve_namespace(
        &self,
        namespace: &str,
        raw: &Value,
    ) -> Result<Value, ValidationError> {
        match self.namespaces.get(namespace) {
            Some(schema) => resolve(raw, schema),
            None => Ok(raw.clone()),
        }
    }

    /// Resolves a whole layered settings document (`{ "<ns>": { ... } }`) against every registered namespace.
    ///
    /// # Errors
    ///
    /// Returns the first namespace's `(namespace, ValidationError)` on failure.
    pub fn resolve_document(
        &self,
        document: &std::collections::BTreeMap<String, Value>,
    ) -> Result<std::collections::BTreeMap<String, Value>, (String, ValidationError)> {
        let mut out = document.clone();
        for (ns, schema) in &self.namespaces {
            let input = document.get(ns).unwrap_or(&Value::Null);
            let resolved = resolve(input, schema).map_err(|err| (ns.clone(), err))?;
            out.insert(ns.clone(), resolved);
        }
        Ok(out)
    }
}

/// Project `schema` into a JSON Schema document.
///
/// Open objects stay open. A required null is still missing, so the caller also runs [`resolve`].
#[must_use]
pub fn project_json_schema(schema: &Schema) -> Value {
    project_json(schema)
}

/// Refuse `value` when the projected schema does.
///
/// # Errors
///
/// The value fails a type, bound, required key, or composition the projection states.
pub fn check_json_schema(value: &Value, schema: &Schema) -> Result<(), String> {
    validate_json_schema(&project_json(schema), value, "$")
}

/// Validate `value` against a JSON Schema this crate knows how to read.
///
/// # Errors
///
/// A keyword this function implements is not satisfied.
pub fn validate_json_schema(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if value.is_null() {
        if schema.get("const").is_some() && schema.get("const") != Some(&Value::Null) {
            return Err(format!(
                "{path} must be {}, got null",
                schema.get("const").unwrap_or(&Value::Null)
            ));
        }
        return Ok(());
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        if branches
            .iter()
            .any(|branch| validate_json_schema(branch, value, path).is_ok())
        {
            return Ok(());
        }
        return Err(format!("{path} matches no alternative"));
    }
    if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            validate_json_schema(branch, value, path)?;
        }
    }
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        return Err(format!("{path} must be {expected}, got {value}"));
    }
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        match kind {
            "string" => {
                let Some(text) = value.as_str() else {
                    return Err(format!("{path} must be a string"));
                };
                let length = text.chars().count() as f64;
                check_json_number(
                    schema,
                    "minLength",
                    "maxLength",
                    length,
                    path,
                    "string length",
                )?;
            }
            "number" => {
                let Some(number) = value.as_f64() else {
                    return Err(format!("{path} must be a number"));
                };
                check_json_number(schema, "minimum", "maximum", number, path, "number")?;
            }
            "integer" => {
                let Some(number) = value.as_f64() else {
                    return Err(format!("{path} must be a number"));
                };
                if number < 0.0 || number.fract() != 0.0 {
                    return Err(format!(
                        "{path} must be a non-negative integer, got {number}"
                    ));
                }
                check_json_number(schema, "minimum", "maximum", number, path, "number")?;
            }
            "boolean" => {
                if !value.is_boolean() {
                    return Err(format!("{path} must be a boolean"));
                }
            }
            "array" => {
                let Some(items) = value.as_array() else {
                    return Err(format!("{path} must be an array"));
                };
                if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                    && (items.len() as u64) < min
                {
                    return Err(format!("{path} must contain at least {min} items"));
                }
                if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                    && (items.len() as u64) > max
                {
                    return Err(format!("{path} must contain at most {max} items"));
                }
                if let Some(item_schema) = schema.get("items") {
                    for (index, item) in items.iter().enumerate() {
                        validate_json_schema(item_schema, item, &format!("{path}[{index}]"))?;
                    }
                }
                if let Some(prefix) = schema.get("prefixItems").and_then(Value::as_array) {
                    if items.len() != prefix.len() {
                        return Err(format!(
                            "{path} must contain {} items, got {}",
                            prefix.len(),
                            items.len()
                        ));
                    }
                    for (index, item_schema) in prefix.iter().enumerate() {
                        validate_json_schema(
                            item_schema,
                            &items[index],
                            &format!("{path}[{index}]"),
                        )?;
                    }
                }
            }
            "object" => {
                let Some(object) = value.as_object() else {
                    return Err(format!("{path} must be an object"));
                };
                let properties = schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(required) = schema.get("required").and_then(Value::as_array) {
                    for name in required.iter().filter_map(Value::as_str) {
                        match object.get(name) {
                            None | Some(Value::Null) => {
                                return Err(format!("{path}.{name} is required"));
                            }
                            Some(_) => {}
                        }
                    }
                }
                let additional = schema
                    .get("additionalProperties")
                    .unwrap_or(&Value::Bool(true));
                for (key, item) in object {
                    if let Some(property) = properties.get(key) {
                        validate_json_schema(property, item, &json_path(path, key))?;
                    } else if additional == &Value::Bool(false) {
                        return Err(format!("{path}.{key} is not allowed"));
                    } else if additional.is_object() {
                        validate_json_schema(additional, item, &json_path(path, key))?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_json_number(
    schema: &Value,
    min_key: &str,
    max_key: &str,
    measured: f64,
    path: &str,
    label: &str,
) -> Result<(), String> {
    if let Some(min) = schema.get(min_key).and_then(Value::as_f64)
        && measured < min
    {
        return Err(format!(
            "{path} {label} must be at least {min}, got {measured}"
        ));
    }
    if let Some(max) = schema.get(max_key).and_then(Value::as_f64)
        && measured > max
    {
        return Err(format!(
            "{path} {label} must be at most {max}, got {measured}"
        ));
    }
    Ok(())
}

fn json_path(path: &str, key: &str) -> String {
    if path == "$" {
        format!("$.{key}")
    } else {
        format!("{path}.{key}")
    }
}

fn project_json(schema: &Schema) -> Value {
    let mut document = match &schema.kind {
        Kind::Any => serde_json::json!({}),
        Kind::Never => serde_json::json!({ "not": {} }),
        Kind::String => serde_json::json!({ "type": "string" }),
        Kind::Number => serde_json::json!({ "type": "number" }),
        Kind::Natural => serde_json::json!({ "type": "integer", "minimum": 0 }),
        Kind::Percent => serde_json::json!({ "type": "number", "minimum": 0, "maximum": 1 }),
        Kind::Boolean => serde_json::json!({ "type": "boolean" }),
        Kind::Const(value) => serde_json::json!({ "const": value }),
        Kind::List => serde_json::json!({ "type": "array" }),
        Kind::Array(inner) => serde_json::json!({ "type": "array", "items": project_json(inner) }),
        Kind::Tuple(items) => serde_json::json!({
            "type": "array",
            "prefixItems": items.iter().map(project_json).collect::<Vec<_>>(),
            "minItems": items.len(),
            "maxItems": items.len(),
        }),
        Kind::Union(parts) => {
            serde_json::json!({ "anyOf": parts.iter().map(project_json).collect::<Vec<_>>() })
        }
        Kind::Intersect(parts) => {
            serde_json::json!({ "allOf": parts.iter().map(project_json).collect::<Vec<_>>() })
        }
        Kind::Record(inner) => serde_json::json!({
            "type": "object",
            "additionalProperties": project_json(inner),
        }),
        Kind::Dict { entries, closed } => {
            let mut properties = Map::new();
            let mut required = Vec::new();
            for (name, entry) in entries {
                if entry.required {
                    required.push(Value::String(name.clone()));
                }
                properties.insert(name.clone(), project_json(entry));
            }
            let mut object = Map::new();
            object.insert("type".to_owned(), serde_json::json!("object"));
            object.insert("properties".to_owned(), Value::Object(properties));
            object.insert(
                "additionalProperties".to_owned(),
                serde_json::json!(!closed),
            );
            if !required.is_empty() {
                object.insert("required".to_owned(), Value::Array(required));
            }
            Value::Object(object)
        }
    };
    if let Some(object) = document.as_object_mut() {
        match &schema.kind {
            Kind::String => {
                if let Some(min) = schema.min {
                    object.insert("minLength".to_owned(), serde_json::json!(min));
                }
                if let Some(max) = schema.max {
                    object.insert("maxLength".to_owned(), serde_json::json!(max));
                }
            }
            Kind::Number | Kind::Natural | Kind::Percent => {
                if let Some(min) = schema.min {
                    let current = object.get("minimum").and_then(Value::as_f64);
                    if current.is_none_or(|current| min > current) {
                        object.insert("minimum".to_owned(), serde_json::json!(min));
                    }
                }
                if let Some(max) = schema.max {
                    object.insert("maximum".to_owned(), serde_json::json!(max));
                }
            }
            Kind::Array(_) | Kind::List => {
                if let Some(min) = schema.min {
                    object.insert("minItems".to_owned(), serde_json::json!(min));
                }
                if let Some(max) = schema.max {
                    object.insert("maxItems".to_owned(), serde_json::json!(max));
                }
            }
            _ => {}
        }
    }
    document
}
