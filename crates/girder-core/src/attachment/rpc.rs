//! Binary and base64 file/image upload helpers and the `fileUploads.upload` RPC method.

use std::sync::Arc;

use serde_json::{Value, json};

use girder_core::{
    AttachmentLimits, EncodedImage, ImageShelf, RemoteError, RemoteRegistry, admit_image,
};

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

pub use girder_core::attachment::normalize::normalize_image_dimensions;

/// Validates and stores an uploaded image stream body and stages a receipt under `session_id`.
///
/// Admitted bytes are normalized under the DSH storage policy before they are written, so the
/// durable reference is the resized / re-encoded form rather than the raw upload.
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
        name: clean_name.clone(),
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
    let policy = girder_core::NormalizationPolicy::default();
    let normalized = girder_core::normalize_image(
        &decoded.data,
        &decoded.media_type,
        width,
        height,
        &policy,
    )
    .map_err(|error| RemoteError::Failed(format!("session/attachment-invalid: {error}")))?;
    let stored = girder_core::DecodedImage {
        data: normalized.data.clone(),
        media_type: normalized.media_type.clone(),
        name: clean_name.or(decoded.name),
    };
    let reference = store
        .insert("", stored)
        .map_err(|error| RemoteError::Failed(format!("gateway/internal: {error}")))?;
    let meta = girder_core::StoredImageMeta {
        id: reference.id.clone(),
        media_type: reference.media_type.clone(),
        bytes: reference.bytes,
        width: Some(normalized.width),
        height: Some(normalized.height),
        name: reference.name.clone(),
    };
    let encoded_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let receipt_id = staged.stage_image(session_id, meta, encoded_bytes);
    let mut image_obj = serde_json::Map::new();
    image_obj.insert("attachmentId".to_owned(), json!(reference.id));
    image_obj.insert("mediaType".to_owned(), json!(reference.media_type));
    image_obj.insert("bytes".to_owned(), json!(reference.bytes));
    let (proj_w, proj_h) = normalize_image_dimensions(
        normalized.width,
        normalized.height,
        girder_core::DEFAULT_REQUEST_LONG_EDGE,
    );
    image_obj.insert("width".to_owned(), json!(normalized.width));
    image_obj.insert("height".to_owned(), json!(normalized.height));
    image_obj.insert(
        "normalizedDimensions".to_owned(),
        json!({ "width": proj_w, "height": proj_h }),
    );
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
