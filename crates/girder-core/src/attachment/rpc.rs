//! The upload half of `session.attachment`: the write method the read method never had.
//!
//! [`crate::attachment`] carries admission (sniff, bounds, canonical base64) and an in-memory store,
//! but nothing turned an encoded upload into a stored image with an id. That left `session.attachment`
//! able to read an image no caller could ever have put there. This module is the missing entrance:
//! it decodes, admits, stores, and answers with the reference the read method takes.
//!
//! # Why the id is minted here
//!
//! [`MemoryStore::put`] takes the id from its caller. A memory shelf keeps that minted id, so two
//! uploads of one screenshot stay two references. A file shelf ignores the minted id and stores the
//! bytes under their SHA-256: the object is immutable, so a second upload of the same bytes is the
//! same reference and cannot overwrite the first.
//!
//! # Why refusal is `InvalidArguments`
//!
//! The neighbouring `session.attachment` reports a bad or unknown reference as
//! [`RemoteError::InvalidArguments`], and a decoded-but-unusable upload is the same class of problem:
//! the caller's input was wrong and re-encoding the file is the fix. `Failed` would read as "the
//! server broke", which would send a client into a retry loop that can never succeed.
//!
//! # Why the paths go through `girder_core::`
//!
//! The crate aliases itself as `girder_core`, and the integration test includes this file by path
//! because wiring the module into `lib.rs` belongs to a different change. Spelling the paths through
//! the crate root keeps one copy of them working from inside the crate and from the test crate.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use girder_core::{
    AttachmentLimits, EncodedImage, ImageShelf, RemoteError, RemoteRegistry, admit_image,
};

/// The namespace the method is served under, matching the read method.
const NAMESPACE: &str = "session";

/// The method name a client calls.
const METHOD: &str = "uploadAttachment";

/// Disambiguates two ids minted in the same millisecond.
///
/// A counter rather than randomness: it needs no dependency, it cannot repeat within the process that
/// owns the store, and the ids stay short enough to read in a log.
static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Registers `session.uploadAttachment`.
///
/// The store is captured rather than passed per call: a caller chooser of destination could store an
/// image where the read method is not looking, and the upload would look lost.
pub fn register_attachment_upload_method<S: ImageShelf + 'static>(
    registry: &mut RemoteRegistry,
    store: &Arc<S>,
) {
    let store = Arc::clone(store);
    registry.register(NAMESPACE, METHOD, move |call| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            let data = required_str(&call.args, "data")?;
            let media_type = required_str(&call.args, "mediaType")?;
            let name = optional_name(&call.args)?;

            // The policy answers the questions the byte limit cannot: whether this kind of file is accepted at all,
            // and whether the session has room for another one. Checked before any decoding for the same reason the
            // size is -- a refused upload should cost nothing.
            let policy = crate::attachment::limits::Policy {
                max_bytes: AttachmentLimits::default().max_image_bytes,
                // The accepted set the crate already publishes, rather than a second list that could drift from it.
                allowed_types: crate::attachment::ACCEPTED_IMAGE_TYPES
                    .iter()
                    .map(|kind| (*kind).to_owned())
                    .collect(),
                max_per_session: store.capacity(),
            };
            // The wire lets a name be omitted, so the policy is asked about a name only when one was sent. Passing an
            // empty one would make an optional field effectively required, which is a different API than the one the
            // schema publishes.
            let named = name.as_deref().unwrap_or("unnamed");
            match crate::attachment::limits::check(
                &policy,
                named,
                media_type,
                u64::try_from(data.len()).unwrap_or(u64::MAX),
                store.len(),
            ) {
                crate::attachment::limits::Verdict::Accept => {}
                crate::attachment::limits::Verdict::Reject(reason) => {
                    return Err(invalid(reason.explain(&policy)));
                }
            }

            let limits = AttachmentLimits::default();
            // Checked before decoding, not after. `admit_image` bounds the decoded size, but by then a
            // hostile `data` has already been expanded into memory; the encoded length is a cheap
            // upper bound on what decoding would allocate. The bound is the same limit, so this only
            // rejects payloads that admission would have refused anyway.
            let max_encoded = u64::try_from(data.len()).unwrap_or(u64::MAX);
            let encoded_limit = (limits.max_image_bytes / 3)
                .saturating_mul(4)
                .saturating_add(4);
            if max_encoded > encoded_limit {
                return Err(invalid(format!(
                    "`data` encodes more than the {}-byte image limit",
                    limits.max_image_bytes
                )));
            }

            let encoded = EncodedImage {
                data: data.to_owned(),
                media_type: media_type.to_owned(),
                name,
            };
            // Admission is the security boundary: it derives the type from the magic bytes and refuses
            // a declaration that disagrees, so a ZIP renamed `.png` never reaches the store.
            let decoded = admit_image(&encoded, &limits)
                .map_err(|error| invalid(format!("`data` is not an acceptable image: {error}")))?;

            let id = allocate_id();
            let reference = match store.insert(&id, decoded) {
                Ok(reference) => reference,
                Err(girder_core::AttachmentError::Store { reason }) => {
                    return Err(RemoteError::Failed(reason));
                }
                Err(error) => return Err(invalid(error.to_string())),
            };

            Ok(json!({
                "attachmentId": reference.id,
                // The verified type, not the caller's declaration: admission already refused a
                // mismatch, so echoing the claim would hide which type the bytes actually are.
                "mediaType": reference.media_type,
                "bytes": reference.bytes,
                // Absent names come back as `null`, matching the read method rather than inventing an
                // empty string that a client would render as a blank filename.
                "name": reference.name,
            }))
        })
    });
}

/// Mints a storage id for one upload.
///
/// A timestamp plus a per-process counter, hex-encoded. The timestamp keeps ids roughly ordered so a
/// log reads chronologically; the counter is what actually guarantees uniqueness inside the process
/// that owns the store, including two uploads in the same millisecond. No process id is mixed in
/// because [`MemoryStore`] is per-process — ids from two processes never meet — and a content hash is
/// rejected on purpose: identical bytes must still be distinguishable uploads, or a reference would
/// change meaning when the same image arrived twice.
fn allocate_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        // A clock set before the epoch yields zero rather than an error: the counter alone still keeps
        // ids unique, so an odd timestamp must not turn an upload into a refusal.
        .map_or(0, |elapsed| elapsed.as_millis());
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("att-{millis:x}-{sequence:x}")
}

/// Reads a required string field.
fn required_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, RemoteError> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("`{field}` must be a string")))
}

/// Reads the optional display name.
///
/// A blank name is treated as absent: it is what a client sends for "no filename", and storing it
/// would render as an empty label rather than nothing.
fn optional_name(args: &Value) -> Result<Option<String>, RemoteError> {
    match args.get("name") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) if name.trim().is_empty() => Ok(None),
        Some(Value::String(name)) => Ok(Some(name.clone())),
        Some(_) => Err(invalid("`name` must be a string")),
    }
}

/// Builds a refusal for this method.
fn invalid(message: impl Into<String>) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: METHOD.to_owned(),
        message: message.into(),
    }
}

async fn ensure_ordinary_session(
    catalog: &dyn girder_core::SessionCatalog,
    session_id: &str,
) -> Result<(), RemoteError> {
    if session_id.trim().is_empty() {
        return Err(RemoteError::InvalidArguments {
            namespace: "fileUploads".to_owned(),
            method: "upload".to_owned(),
            message: "`sessionId` is required".to_owned(),
        });
    }
    let exists = catalog.open(session_id).is_some() || catalog.read(session_id).await.is_some();
    if !exists {
        return Err(RemoteError::Failed(format!(
            "session/not-found: session \"{session_id}\" is not attached"
        )));
    }
    if catalog
        .session_header(session_id)
        .and_then(|header| header.origin)
        .as_deref()
        == Some("subagent")
    {
        return Err(RemoteError::Failed(
            "subagent/attachment-invalid: subagent conversations do not accept file uploads"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Persists raw bytes as a verbatim file upload and stages a receipt under `session_id`.
///
/// # Errors
///
/// Returns [`RemoteError`] when the session is missing, is a subagent, or storage fails.
pub async fn upload_file_binary(
    catalog: &dyn girder_core::SessionCatalog,
    store: &girder_core::AttachmentFileStore,
    staged: &girder_core::StagedUploadRegistry,
    session_id: &str,
    bytes: &[u8],
    name: Option<&str>,
) -> Result<Value, RemoteError> {
    ensure_ordinary_session(catalog, session_id).await?;
    let file = store
        .save_file(bytes, name)
        .map_err(|error| RemoteError::Failed(format!("gateway/internal: {error}")))?;
    let receipt_id = staged.stage_file(session_id, file.clone());
    let mut file_obj = serde_json::Map::new();
    file_obj.insert("attachmentId".to_owned(), json!(file.id));
    if !file.name.is_empty() {
        file_obj.insert("name".to_owned(), json!(file.name));
    }
    file_obj.insert("bytes".to_owned(), json!(file.bytes));
    Ok(json!({
        "receiptId": receipt_id,
        "file": Value::Object(file_obj),
    }))
}

/// Validates and stores an uploaded image stream body and stages a receipt under `session_id`.
///
/// # Errors
///
/// Returns [`RemoteError`] when the session is missing/subagent, `media_type` is unsupported,
/// bytes exceed deployment limits, or magic-byte / header validation fails.
pub async fn upload_image_binary(
    catalog: &dyn girder_core::SessionCatalog,
    store: &girder_core::AttachmentFileStore,
    staged: &girder_core::StagedUploadRegistry,
    session_id: &str,
    bytes: &[u8],
    media_type: &str,
    name: Option<&str>,
) -> Result<Value, RemoteError> {
    ensure_ordinary_session(catalog, session_id).await?;
    if !girder_core::ACCEPTED_IMAGE_TYPES.contains(&media_type) {
        return Err(RemoteError::Failed(format!(
            "session/attachment-invalid: Image type {media_type} is not accepted by this deployment."
        )));
    }
    let limits = AttachmentLimits::default();
    let max_bytes = limits.max_image_bytes.min(limits.max_batch_bytes);
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(RemoteError::Failed(
            "session/attachment-invalid: Image exceeds the configured byte limit.".to_owned(),
        ));
    }
    let clean_name = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned);
    let encoded = EncodedImage {
        data: girder_core::encode_base64(bytes),
        media_type: media_type.to_owned(),
        name: clean_name,
    };
    let decoded = admit_image(&encoded, &limits)
        .map_err(|error| RemoteError::Failed(format!("session/attachment-invalid: {error}")))?;
    let Some((width, height)) = girder_core::image_dimensions(&decoded.media_type, &decoded.data)
    else {
        return Err(RemoteError::Failed(
            "session/attachment-invalid: Image header does not contain valid dimensions."
                .to_owned(),
        ));
    };
    let pixels = width.saturating_mul(height);
    if width > girder_core::DEFAULT_MAX_IMAGE_DIMENSION
        || height > girder_core::DEFAULT_MAX_IMAGE_DIMENSION
        || pixels > girder_core::DEFAULT_MAX_IMAGE_PIXELS
    {
        return Err(RemoteError::Failed(
            "session/attachment-invalid: Image dimensions exceed the configured limit.".to_owned(),
        ));
    }
    let reference = store
        .insert("", decoded)
        .map_err(|error| RemoteError::Failed(format!("gateway/internal: {error}")))?;
    let meta = girder_core::StoredImageMeta {
        id: reference.id.clone(),
        media_type: reference.media_type.clone(),
        bytes: reference.bytes,
        width: Some(width),
        height: Some(height),
        name: reference.name.clone(),
    };
    let encoded_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let receipt_id = staged.stage_image(session_id, meta, encoded_bytes);
    let mut image_obj = serde_json::Map::new();
    image_obj.insert("attachmentId".to_owned(), json!(reference.id));
    image_obj.insert("mediaType".to_owned(), json!(reference.media_type));
    image_obj.insert("bytes".to_owned(), json!(reference.bytes));
    image_obj.insert("width".to_owned(), json!(width));
    image_obj.insert("height".to_owned(), json!(height));
    if let Some(name) = reference.name {
        image_obj.insert("name".to_owned(), json!(name));
    }
    Ok(json!({
        "receiptId": receipt_id,
        "image": Value::Object(image_obj),
    }))
}

/// Registers `fileUploads.upload` for base64-encoded browser file uploads.
pub fn register_file_uploads_method(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn girder_core::SessionCatalog>,
    store: &Arc<girder_core::AttachmentFileStore>,
    staged: &Arc<girder_core::StagedUploadRegistry>,
) {
    let catalog = Arc::clone(catalog);
    let store = Arc::clone(store);
    let staged = Arc::clone(staged);
    registry.register("fileUploads", "upload", move |call| {
        let catalog = Arc::clone(&catalog);
        let store = Arc::clone(&store);
        let staged = Arc::clone(&staged);
        Box::pin(async move {
            let session_id = call
                .args
                .get("agentId")
                .or_else(|| call.args.get("sessionId"))
                .or_else(|| call.args.get("agent"))
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "fileUploads".to_owned(),
                    method: "upload".to_owned(),
                    message: "`agentId` is required".to_owned(),
                })?;
            let request = girder_core::api::remote::call_fields(&call.args);
            let data = request.get("data").and_then(Value::as_str).ok_or_else(|| {
                RemoteError::InvalidArguments {
                    namespace: "fileUploads".to_owned(),
                    method: "upload".to_owned(),
                    message: "`data` must be a string".to_owned(),
                }
            })?;
            let name = match request.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => {
                    return Err(RemoteError::InvalidArguments {
                        namespace: "fileUploads".to_owned(),
                        method: "upload".to_owned(),
                        message: "`name` must be a string".to_owned(),
                    });
                }
            };
            let bytes = girder_core::decode_base64_canonical(data).map_err(|_| {
                RemoteError::Failed(
                    "session/attachment-invalid: File upload is not canonical base64.".to_owned(),
                )
            })?;
            upload_file_binary(catalog.as_ref(), &store, &staged, session_id, &bytes, name).await
        })
    });
}
