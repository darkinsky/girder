//! The language-model seam: request shapes, stream chunks, and the provider trait.
//!
//! Upstream `packages/llm/llm` is 4,145 lines of source across a dozen files. This module carries
//! only what the vertical slice needs: the message and content vocabulary, the chunk vocabulary a
//! stream emits, and one trait a provider implements.
//!
//! # What was dropped, and why
//!
//! Upstream's `LlmConfigurableProvider`, model discovery, image pricing, badges, and replay
//! envelopes are all about *administering* providers from the GUI. None of them is on the path from
//! a prompt to a streamed answer, so none of them is here. They belong with phase 6's RPC surface,
//! where the client asks for them.
//!
//! # Cancellation is a parameter
//!
//! Every fallible async seam takes a [`CancellationToken`] explicitly. Upstream passes an
//! `AbortSignal` held in `exec.signal` and relies on holders registering listeners; Rust has no
//! equivalent ambient propagation (`task_local!` does not cross `tokio::spawn` — measured in phase
//! 1), so the token travels as an argument. An explicitly-passed token cannot be forgotten silently
//! the way an ambient one can be ignored.

pub mod attempt;
pub mod block_assembler;
pub mod deepseek;
pub mod deepseek_files;
pub mod deepseek_options;
pub mod deepseek_serialize;
pub mod default_model;
pub mod extra;
pub mod image_block;
pub mod image_tokens;
pub mod listing_cache;
pub mod listing_fetch;
pub mod llm_final;
pub mod openai;
pub mod pi_ai_apply;
pub mod pi_ai_runtime;
pub mod provider_catalog;
pub mod providers;
pub mod remote;
pub mod request_header;
pub mod retry;
pub mod retry_event;
pub mod retrying_provider;
pub mod stream;
pub mod stream_blocks;
pub mod stream_method;
pub mod stream_stall;
pub mod token_measurement;
pub mod token_meter;
pub mod token_projection;

use std::pin::Pin;

use futures::Stream;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;
use crate::util::brand::ToolCallId;

/// A boxed chunk stream.
///
/// `Send` because the loop spawns and the CLI drives it from another task; see migration-plan
/// §1.3 constraint three for what that forces on providers.
pub type ChunkStream = Pin<Box<dyn Stream<Item = StreamChunk> + Send>>;

/// Pixel size of an image before normalization scaled it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageOriginalDimensions {
    /// Width in pixels.
    pub width: u64,
    /// Height in pixels.
    pub height: u64,
}

/// Durable image reference stored on a session-log content block.
///
/// Upstream logs the whole [`ImageAttachmentRef`]: id, media type, byte length, dimensions, an
/// optional name, and `originalDimensions` when normalization scaled the raster. Older Girder logs
/// stored only the id string. Both shapes deserialize; a value that knows any of the extra fields
/// serializes as the object, and an id-only value stays a string so existing logs round-trip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageContentRef {
    /// Opaque storage identifier, `sha256:<64 hex>` by convention.
    id: String,
    /// Media type verified from the stored bytes, when the log recorded it.
    media_type: Option<String>,
    /// Exact encoded byte length, when the log recorded it.
    bytes: Option<u64>,
    /// Encoded width in pixels, when the log recorded it.
    width: Option<u64>,
    /// Encoded height in pixels, when the log recorded it.
    height: Option<u64>,
    /// Display name stripped of local path information.
    name: Option<String>,
    /// Input dimensions after orientation and before normalization scaling.
    original_dimensions: Option<ImageOriginalDimensions>,
}

impl ImageContentRef {
    /// A reference that names an id and nothing else.
    ///
    /// Old logs and callers that have not loaded the sidecar use this. Hydration fills the rest
    /// from the attachment store.
    #[must_use]
    pub fn id_only(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            media_type: None,
            bytes: None,
            width: None,
            height: None,
            name: None,
            original_dimensions: None,
        }
    }

    /// Copies the fields a stored image reference already proved.
    #[must_use]
    pub fn from_image_ref(reference: &crate::attachment::ImageRef) -> Self {
        Self {
            id: reference.id.clone(),
            media_type: Some(reference.media_type.clone()),
            bytes: Some(reference.bytes),
            width: reference.width,
            height: reference.height,
            name: reference.name.clone(),
            original_dimensions: original_pair(reference.original_width, reference.original_height),
        }
    }

    /// Copies sidecar metadata, including dimensions recorded beside the object.
    #[must_use]
    pub fn from_stored_meta(meta: &crate::attachment::StoredImageMeta) -> Self {
        Self {
            id: meta.id.clone(),
            media_type: Some(meta.media_type.clone()),
            bytes: Some(meta.bytes),
            width: meta.width,
            height: meta.height,
            name: meta.name.clone(),
            original_dimensions: original_pair(meta.original_width, meta.original_height),
        }
    }

    /// The storage id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The storage id, named so map lookups and string APIs can take it directly.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.id
    }

    /// Owned storage id, for maps keyed by the string form.
    #[must_use]
    pub fn id_string(&self) -> String {
        self.id.clone()
    }

    /// Recorded media type.
    #[must_use]
    pub fn media_type(&self) -> Option<&str> {
        self.media_type.as_deref()
    }

    /// Recorded encoded length.
    #[must_use]
    pub const fn bytes(&self) -> Option<u64> {
        self.bytes
    }

    /// Recorded width.
    #[must_use]
    pub const fn width(&self) -> Option<u64> {
        self.width
    }

    /// Recorded height.
    #[must_use]
    pub const fn height(&self) -> Option<u64> {
        self.height
    }

    /// Recorded display name.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Dimensions before normalization scaling.
    #[must_use]
    pub const fn original_dimensions(&self) -> Option<ImageOriginalDimensions> {
        self.original_dimensions
    }

    fn has_metadata(&self) -> bool {
        self.media_type.is_some()
            || self.bytes.is_some()
            || self.width.is_some()
            || self.height.is_some()
            || self.name.is_some()
            || self.original_dimensions.is_some()
    }
}

fn original_pair(width: Option<u64>, height: Option<u64>) -> Option<ImageOriginalDimensions> {
    match (width, height) {
        (Some(width), Some(height)) => Some(ImageOriginalDimensions { width, height }),
        _ => None,
    }
}

impl From<String> for ImageContentRef {
    fn from(id: String) -> Self {
        Self::id_only(id)
    }
}

impl From<&str> for ImageContentRef {
    fn from(id: &str) -> Self {
        Self::id_only(id)
    }
}

impl std::fmt::Display for ImageContentRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.id)
    }
}

impl PartialEq<str> for ImageContentRef {
    fn eq(&self, other: &str) -> bool {
        self.id == other
    }
}

impl PartialEq<String> for ImageContentRef {
    fn eq(&self, other: &String) -> bool {
        self.id == *other
    }
}

impl AsRef<str> for ImageContentRef {
    fn as_ref(&self) -> &str {
        &self.id
    }
}

impl std::borrow::Borrow<str> for ImageContentRef {
    fn borrow(&self) -> &str {
        &self.id
    }
}

impl std::ops::Deref for ImageContentRef {
    type Target = str;

    fn deref(&self) -> &str {
        &self.id
    }
}

impl Serialize for ImageContentRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if !self.has_metadata() {
            return serializer.serialize_str(&self.id);
        }
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("attachmentId", &self.id)?;
        if let Some(media_type) = &self.media_type {
            map.serialize_entry("mediaType", media_type)?;
        }
        if let Some(bytes) = self.bytes {
            map.serialize_entry("bytes", &bytes)?;
        }
        if let Some(width) = self.width {
            map.serialize_entry("width", &width)?;
        }
        if let Some(height) = self.height {
            map.serialize_entry("height", &height)?;
        }
        if let Some(name) = &self.name {
            map.serialize_entry("name", name)?;
        }
        if let Some(dimensions) = self.original_dimensions {
            map.serialize_entry(
                "originalDimensions",
                &serde_json::json!({
                    "width": dimensions.width,
                    "height": dimensions.height,
                }),
            )?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ImageContentRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(id) => Ok(Self::id_only(id)),
            serde_json::Value::Object(record) => {
                let id = record
                    .get("attachmentId")
                    .or_else(|| record.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        serde::de::Error::custom("image attachment object requires attachmentId")
                    })?
                    .to_owned();
                let number = |key: &str| record.get(key).and_then(serde_json::Value::as_u64);
                let original = record.get("originalDimensions").and_then(|value| {
                    let width = value.get("width").and_then(serde_json::Value::as_u64)?;
                    let height = value.get("height").and_then(serde_json::Value::as_u64)?;
                    Some(ImageOriginalDimensions { width, height })
                });
                Ok(Self {
                    id,
                    media_type: record
                        .get("mediaType")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    bytes: number("bytes"),
                    width: number("width"),
                    height: number("height"),
                    name: record
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    original_dimensions: original,
                })
            }
            _ => Err(serde::de::Error::custom(
                "image attachment must be an id string or an object",
            )),
        }
    }
}

/// One block of message or tool content.
///
/// Mirrors upstream's `ContentBlockMap` minus the merge-extensibility: a plugin cannot add a block
/// type, because Rust enums are closed. Upstream's `declare module` extension point is the same
/// mechanism the plan abandons (§1.2, third layer), and the known block types are enough for the
/// slice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ContentBlock {
    /// Text visible to the user.
    Text {
        /// The text.
        text: String,
    },

    /// Reasoning content, distinct from visible text.
    Reasoning {
        /// The reasoning text.
        text: String,
    },

    /// A tool invocation requested by the model.
    ///
    /// `arguments` is the raw JSON string the model produced, not a parsed value: a provider may
    /// stream it in pieces and the session log must record exactly what arrived.
    ToolCall {
        /// Provider-issued call id, correlating with the matching result.
        id: ToolCallId,
        /// Tool name as the model wrote it.
        name: String,
        /// Raw JSON string of the arguments.
        arguments: String,
    },

    /// An image reference. The bytes live in the attachment service, not in the log.
    ///
    /// `attachment` carries the full reference when admission knew it, and only the id when the
    /// log was written before those fields were stored. Readers prefer the logged fields and fall
    /// back to the sidecar for anything missing.
    Image {
        /// Durable image reference.
        attachment: ImageContentRef,
    },

    /// A file reference. Providers see deterministic handle text, never the bytes.
    File {
        /// Opaque attachment reference.
        attachment: String,
    },

    /// A tool that became visible on this turn. Upstream `tool-addition`.
    #[serde(rename = "tool-addition")]
    ToolAddition {
        /// The tool that was added.
        #[serde(rename = "toolName")]
        tool_name: String,
    },

    /// A tool that left the visible set. Upstream `tool-removal`.
    #[serde(rename = "tool-removal")]
    ToolRemoval {
        /// The tool that was removed.
        #[serde(rename = "toolName")]
        tool_name: String,
    },
}

impl ContentBlock {
    /// The block's `type` tag.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::Reasoning { .. } => "reasoning",
            Self::ToolCall { .. } => "tool-call",
            Self::Image { .. } => "image",
            Self::File { .. } => "file",
            Self::ToolAddition { .. } => "tool-addition",
            Self::ToolRemoval { .. } => "tool-removal",
        }
    }
}

/// Who authored a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The system prompt, admitted as `system/message` on the derived history.
    System,
    /// Tool changes riding a turn. Upstream `developer`.
    Developer,
    /// The end user.
    User,
    /// The model.
    Assistant,
    /// The harness, carrying tool results and injected context.
    Tool,
}

/// One conversation message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Durable identity used by `projectToolUpdates` to match developer messages.
    ///
    /// Request-only messages may omit it. Derived history copies the session message id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Who authored it.
    pub role: Role,
    /// Its blocks.
    pub content: Vec<ContentBlock>,
    /// For a `tool` message, the call it answers.
    ///
    /// Required by the Messages protocol rather than advisory: every `tool_use` block must be
    /// answered by a `tool_result` in the immediately following message, and the only thing that
    /// links them is this id. Omitting it produces a request the API rejects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
}

impl Message {
    /// Builds a message with no tool correlation.
    #[must_use]
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self {
            id: None,
            role,
            content,
            tool_call_id: None,
        }
    }

    /// Builds a tool message answering `call_id`.
    #[must_use]
    pub fn tool_result(call_id: ToolCallId, content: Vec<ContentBlock>) -> Self {
        Self {
            id: None,
            role: Role::Tool,
            content,
            tool_call_id: Some(call_id),
        }
    }

    /// Names this request position with a durable message id.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// How a model accepts native tool declarations that change mid-conversation.
///
/// Upstream `ToolUpdate`. Absent on a route means every request declares the complete current list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolUpdate {
    /// Additions and removals ride developer messages.
    InHistory,
    /// Additions ride developer messages; removals rebuild the declaration list.
    AdditionOnly,
}

/// A JSON-schema description of a tool, as sent to the model.
///
/// `parameters` stays a raw JSON value rather than a typed schema: every provider wants the JSON
/// Schema object verbatim, and parsing it here would be work with no consumer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSchema {
    /// Tool name the model calls.
    pub name: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON Schema object for the arguments.
    pub parameters: serde_json::Value,
    /// Requests deferred loading of the tool definition. Upstream `deferLoading`.
    ///
    /// Only `true` is meaningful: a deferred declaration stays unavailable until a later
    /// `tool-addition` activates it. Omitted from the wire when false.
    #[serde(
        default,
        rename = "deferLoading",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub defer_loading: bool,
}

impl ToolSchema {
    /// Builds an immediately available tool declaration.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            defer_loading: false,
        }
    }

    /// Marks this declaration as deferred until a later addition activates it.
    #[must_use]
    pub fn deferred(mut self) -> Self {
        self.defer_loading = true;
        self
    }

    /// A copy without the deferred-loading flag.
    #[must_use]
    pub fn immediate(&self) -> Self {
        let mut tool = self.clone();
        tool.defer_loading = false;
        tool
    }
}

/// Why a response stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FinishReason {
    /// The model finished its turn.
    Stop,
    /// The model hit its output limit.
    Length,
    /// The model asked for one or more tools.
    ToolCalls,
    /// The caller cancelled.
    Aborted,
    /// The provider failed.
    Error {
        /// Human-readable failure.
        message: String,
    },
}

/// Token accounting for one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Prompt tokens billed.
    pub input: u64,
    /// Completion tokens billed.
    pub output: u64,
    /// Cached prompt tokens, when the provider reports them.
    pub cached: u64,
}

/// One delta in a streamed response.
///
/// The discriminant list mirrors upstream's `StreamChunk` exactly, including that tool arguments
/// stay raw JSON strings and that `usage` arrives before the terminal `finish`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum StreamChunk {
    /// A block is starting at `index`.
    BlockStart {
        /// Position this block occupies in the assembled message.
        index: usize,
        /// What kind of block it is.
        block_type: String,
    },

    /// More visible text for the block at `index`.
    TextDelta {
        /// Block position.
        index: usize,
        /// Appended text.
        text: String,
    },

    /// More reasoning text for the block at `index`.
    ReasoningDelta {
        /// Block position.
        index: usize,
        /// Appended text.
        text: String,
    },

    /// More of a tool call's name or arguments.
    ToolCallDelta {
        /// Block position.
        index: usize,
        /// Call id, stable across the call's deltas.
        id: ToolCallId,
        /// Name, when this delta carries it.
        name: Option<String>,
        /// Appended raw JSON.
        arguments_delta: String,
    },

    /// The block at `index` is complete.
    BlockEnd {
        /// Block position.
        index: usize,
        /// The assembled block.
        block: ContentBlock,
    },

    /// Token accounting. Always precedes `finish`.
    Usage(TokenUsage),

    /// The response is complete.
    Finish {
        /// Why it stopped.
        reason: FinishReason,
    },
}

/// A fully assembled response, built by folding the chunk stream.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssistantMessage {
    /// The assembled blocks, in index order.
    pub content: Vec<ContentBlock>,
    /// Token accounting, when the provider reported it.
    pub usage: Option<TokenUsage>,
    /// Why the response stopped.
    pub finish: Option<FinishReason>,
}

impl AssistantMessage {
    /// Folds a chunk stream into one message.
    ///
    /// Kept separate from the provider so every provider is assembled the same way — the one place
    /// where "accumulate tool arguments as a string" is decided.
    ///
    /// # Errors
    ///
    /// Returns [`AssembleError::Unfinished`] when the stream ends without a terminal `finish`. A
    /// stream that just stops is a provider bug, and silently accepting a truncated answer would
    /// make it invisible.
    pub fn from_chunks(
        chunks: impl IntoIterator<Item = StreamChunk>,
    ) -> Result<Self, AssembleError> {
        let mut slots: Vec<Option<ContentBlock>> = Vec::new();
        // The block kind announced by `block-start`, used only when no `block-end` arrived.
        let mut kinds: Vec<String> = Vec::new();
        let mut text: Vec<TextAccumulator> = Vec::new();
        let mut usage = None;
        let mut finish = None;

        for chunk in chunks {
            match chunk {
                StreamChunk::BlockStart { index, block_type } => {
                    // Record only the *kind* of block being streamed; the content is accumulated
                    // from the deltas and materialized below. Seeding an empty block here would
                    // shadow the accumulated text at materialization time.
                    ensure_len(&mut slots, index);
                    ensure_len(&mut kinds, index);
                    kinds[index] = block_type;
                }
                StreamChunk::TextDelta { index, text: delta } => {
                    ensure_len(&mut text, index);
                    text[index].visible.push_str(&delta);
                }
                StreamChunk::ReasoningDelta { index, text: delta } => {
                    ensure_len(&mut text, index);
                    text[index].reasoning.push_str(&delta);
                }
                StreamChunk::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                } => {
                    ensure_len(&mut slots, index);
                    match &mut slots[index] {
                        Some(ContentBlock::ToolCall {
                            arguments,
                            name: existing,
                            ..
                        }) => {
                            arguments.push_str(&arguments_delta);
                            if let Some(name) = name {
                                existing.push_str(&name);
                            }
                        }
                        other => {
                            *other = Some(ContentBlock::ToolCall {
                                id,
                                name: name.unwrap_or_default(),
                                arguments: arguments_delta,
                            });
                        }
                    }
                }
                StreamChunk::BlockEnd { index, block } => {
                    ensure_len(&mut slots, index);
                    // A `block-end` may carry the assembled content or an empty placeholder,
                    // depending on the provider. An empty one must not overwrite what the deltas
                    // accumulated: the DeepSeek adapter emits an empty block and relies on the
                    // deltas, so taking it verbatim produced an assistant message with no text.
                    // A textual block with no text is the placeholder shape; any other block (a
                    // tool call, an image reference) is real content even when small.
                    let is_placeholder = matches!(
                        &block,
                        ContentBlock::Text { text } | ContentBlock::Reasoning { text }
                            if text.is_empty()
                    );
                    // A placeholder never lands in a slot. When no `block-end` content arrived the
                    // materialization step below builds the block from the accumulated deltas, which
                    // is the only path that has them.
                    if !is_placeholder {
                        slots[index] = Some(block);
                    }
                }
                StreamChunk::Usage(accounting) => usage = Some(accounting),
                StreamChunk::Finish { reason } => finish = Some(reason),
            }
        }

        let finish = finish.ok_or(AssembleError::Unfinished)?;
        let content = slots
            .into_iter()
            .enumerate()
            .filter_map(|(index, block)| {
                block.or_else(|| {
                    let kind = kinds.get(index).map(String::as_str).unwrap_or_default();
                    if kind == "tool-call" {
                        // A tool call whose deltas never produced a name is not a block.
                        return None;
                    }
                    let accumulated = text.get(index);
                    let visible = accumulated.map(|t| t.visible.as_str()).unwrap_or_default();
                    let reasoning = accumulated
                        .map(|t| t.reasoning.as_str())
                        .unwrap_or_default();
                    if !visible.is_empty() {
                        Some(ContentBlock::Text {
                            text: visible.to_owned(),
                        })
                    } else if !reasoning.is_empty() {
                        Some(ContentBlock::Reasoning {
                            text: reasoning.to_owned(),
                        })
                    } else {
                        None
                    }
                })
            })
            .collect();

        Ok(Self {
            content,
            usage,
            finish: Some(finish),
        })
    }

    /// The concatenated visible text.
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The tool calls the model requested, in order.
    #[must_use]
    pub fn tool_calls(&self) -> Vec<(ToolCallId, &str, &str)> {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                } => Some((id.clone(), name.as_str(), arguments.as_str())),
                _ => None,
            })
            .collect()
    }
}

/// Text accumulated for one block position, used when no `block-end` arrived.
#[derive(Default)]
struct TextAccumulator {
    reasoning: String,
    visible: String,
}

fn ensure_len<T: Default>(slots: &mut Vec<T>, index: usize) {
    if slots.len() <= index {
        slots.resize_with(index + 1, T::default);
    }
}

/// A failure while assembling a stream.
#[derive(Debug, thiserror::Error)]
pub enum AssembleError {
    /// The stream ended without a terminal `finish` chunk.
    #[error("stream ended without a `finish` chunk")]
    Unfinished,
}

/// One LLM request.
#[derive(Clone, Debug)]
pub struct LlmRequest {
    /// Provider-facing model id.
    pub model: String,
    /// The conversation so far.
    pub messages: Vec<Message>,
    /// Tools the model may call.
    pub tools: Vec<ToolSchema>,
    /// System prompt, when the caller supplies one.
    pub system_prompt: Option<String>,
    /// Output token limit.
    pub max_tokens: Option<u32>,
    /// Reasoning effort (`"off"`, `"low"`, `"high"`, `"max"`), when requested.
    pub reasoning_effort: Option<String>,
    /// Why this call exists. A compaction summary is `"compaction"`; an ordinary turn leaves it empty.
    pub purpose: Option<String>,
    /// Historical tool declarations for adapter-owned updates. Upstream `Session.toolHistory()`.
    pub tool_history: Option<ToolHistory>,
}

impl LlmRequest {
    /// Detaches a snapshot so later mutation of the source history cannot rewrite this request.
    ///
    /// Upstream `deepFreeze`s derived messages at dispatch. Rust request values are owned, so the
    /// equivalent is a deep copy taken at the same boundary.
    #[must_use]
    pub fn freeze(&self) -> Self {
        self.clone()
    }
}

/// Folded request-header tools plus later developer-message updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolHistory {
    /// Declarations from the header that started the current series.
    pub tools: Vec<ToolSchema>,
    /// Later additions resolved against the header named by `developer/message`.
    pub updates: Vec<ToolHistoryUpdate>,
}

/// One developer-message update in [`ToolHistory`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolHistoryUpdate {
    /// The developer message id.
    pub message_id: String,
    /// Definitions added by that message.
    pub additions: Vec<ToolSchema>,
}

impl LlmRequest {
    /// Builds a request with everything optional unset.
    #[must_use]
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: Vec::new(),
            system_prompt: None,
            max_tokens: None,
            reasoning_effort: None,
            purpose: None,
            tool_history: None,
        }
    }

    /// Names why this call exists. An ordinary turn leaves it unset.
    #[must_use]
    pub fn with_purpose(mut self, purpose: impl Into<String>) -> Self {
        self.purpose = Some(purpose.into());
        self
    }

    /// Sets the reasoning effort.
    #[must_use]
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }

    /// Sets the tools offered to the model.
    #[must_use]
    pub fn with_tools(mut self, tools: Vec<ToolSchema>) -> Self {
        self.tools = tools;
        self
    }

    /// Sets the system prompt.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Sets the output limit.
    #[must_use]
    pub fn with_max_tokens(mut self, max: u32) -> Self {
        self.max_tokens = Some(max);
        self
    }
}

/// A failure a provider may report.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// The provider returned an error status.
    #[error("provider error: {0}")]
    Provider(String),

    /// The caller cancelled before the response completed.
    #[error("request cancelled")]
    Cancelled,

    /// A model switch was refused because compaction could not fit the new window.
    ///
    /// The previous request route is left in place. The display text is the sentence clients match.
    #[error(
        "MODEL_SWITCH_COMPACTION_FAILED: Cannot switch to {provider}/{model}: context compaction failed: {message}. The previous request model is preserved; retry or select a model with a larger context window."
    )]
    ModelSwitchCompactionFailed {
        /// Provider the caller tried to select.
        provider: String,
        /// Model the caller tried to select.
        model: String,
        /// Why compaction stopped.
        message: String,
    },
}

impl LlmError {
    /// Stable routing code for this failure.
    ///
    /// [`Self::Provider`] stays [`crate::llm::extra::UNKNOWN`] here. Its transport code is the
    /// string classification in [`crate::llm::retrying_provider::retry_code`], which has to read
    /// the provider's own text. Dedicated variants return their code directly.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Cancelled => "CANCELLED",
            Self::ModelSwitchCompactionFailed { .. } => {
                crate::llm::extra::MODEL_SWITCH_COMPACTION_FAILED
            }
            Self::Provider(_) => crate::llm::extra::UNKNOWN,
        }
    }
}

/// A source of model responses.
///
/// Implementors are the only place that knows a provider's wire format. Everything above — the
/// loop, the session log, the tool executor — sees [`StreamChunk`] and nothing else, which is what
/// keeps a provider swappable.
pub trait LlmProvider: Send + Sync {
    /// Streams one response.
    ///
    /// The returned stream must observe `cancel`: a cancelled call is dropped, not left running.
    /// Providers normalize their own failures into a terminal `finish` chunk where they can; a
    /// failure that prevents the stream from starting at all is returned here.
    fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> BoxFut<Result<ChunkStream, LlmError>>;

    /// An agent turn may carry a session log. Providers that do not support it ignore it.
    fn stream_with_session(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
        _log: Option<crate::session::session_final::TurnLog>,
    ) -> BoxFut<Result<ChunkStream, LlmError>> {
        self.stream(request, cancel)
    }
}

/// The registry key for the active provider.
pub struct LlmKey;

impl crate::ServiceKey for LlmKey {
    type Service = dyn LlmProvider;
    const ID: &'static str = "llm";
}

#[cfg(test)]
mod image_ref_tests {
    use super::{ContentBlock, ImageContentRef, ImageOriginalDimensions};

    #[test]
    fn an_id_only_image_round_trips_as_a_string_and_a_full_ref_as_an_object() {
        let legacy = ContentBlock::Image {
            attachment: ImageContentRef::id_only("sha256:abc"),
        };
        let legacy_json = serde_json::to_value(&legacy).expect("legacy");
        assert_eq!(legacy_json["attachment"], "sha256:abc");
        let restored: ContentBlock = serde_json::from_value(legacy_json).expect("restore legacy");
        assert_eq!(restored, legacy);

        let full = ImageContentRef::from_image_ref(&crate::attachment::ImageRef {
            id: "sha256:abc".to_owned(),
            media_type: "image/png".to_owned(),
            bytes: 69,
            name: Some("red.png".to_owned()),
            width: Some(1),
            height: Some(1),
            original_width: Some(4),
            original_height: Some(2),
        });
        let block = ContentBlock::Image {
            attachment: full.clone(),
        };
        let json = serde_json::to_value(&block).expect("full");
        assert_eq!(json["attachment"]["attachmentId"], "sha256:abc");
        assert_eq!(json["attachment"]["mediaType"], "image/png");
        assert_eq!(json["attachment"]["bytes"], 69);
        assert_eq!(json["attachment"]["width"], 1);
        assert_eq!(json["attachment"]["height"], 1);
        assert_eq!(json["attachment"]["name"], "red.png");
        assert_eq!(json["attachment"]["originalDimensions"]["width"], 4);
        assert_eq!(json["attachment"]["originalDimensions"]["height"], 2);
        let restored: ContentBlock = serde_json::from_value(json).expect("restore full");
        assert_eq!(restored, block);
        assert_eq!(
            full.original_dimensions(),
            Some(ImageOriginalDimensions {
                width: 4,
                height: 2
            })
        );
    }

    #[test]
    fn an_old_log_object_without_extra_fields_still_yields_the_id() {
        let block: ContentBlock = serde_json::from_value(serde_json::json!({
            "type": "image",
            "attachment": { "attachmentId": "sha256:old" }
        }))
        .expect("object id");
        let ContentBlock::Image { attachment } = block else {
            panic!("image");
        };
        assert_eq!(attachment.id(), "sha256:old");
        assert!(attachment.media_type().is_none());
    }
}
