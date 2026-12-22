//! `session.openWorkspacePath`: the cursor-named spelling of `host.openPath`.
//!
//! Upstream has both. `openWorkspacePath` lives on the session controller because a client opens a path *in the context
//! of a session*, and `host.openPath` lives on the host because the operation is the host's. They are one operation with
//! two names, and this module makes the session-named one call the host-named one rather than implementing opening
//! twice -- two implementations of "hand a path to the desktop" would diverge first on the platform quirks, which are
//! exactly the part nobody re-tests.
//!
//! # Why the response shape differs from `host.openPath`
//!
//! Upstream's session method answers `{ opened, action, path }`; the host method answers the same. The session-named
//! one also answers `workspacePathApplications`, which lists what could open the path, and that needs a platform probe
//! this build does not have. It is declared a gap rather than answered with a guess.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::host::rpc::Opener;

/// The namespace and method this module registers.
pub const NAMESPACE: &str = "session";
/// The method name.
pub const METHOD: &str = "openWorkspacePath";

/// Registers `session.openWorkspacePath`.
///
/// Delegates to the same opener `host.openPath` uses, so the two answers cannot disagree about whether opening is
/// possible or about which program did it.
pub fn register_open_workspace_path(
    registry: &mut RemoteRegistry,
    workspace: &Path,
    opener: &Arc<dyn Opener>,
) {
    let workspace = workspace.to_path_buf();
    let opener = Arc::clone(opener);
    registry.register(NAMESPACE, METHOD, move |call: RemoteCall| {
        let workspace = workspace.clone();
        let opener = Arc::clone(&opener);
        Box::pin(async move { open(&call.args, &workspace, &opener).await })
    });
    // Declared as a write: opening a path is not a read of the harness's data, and a read-only policy that refused it
    // is refusing the desktop handoff rather than a listing.
    registry.declare(
        NAMESPACE,
        METHOD,
        crate::guard::access::Declaration::write("workspace"),
    );
}

/// Runs one open request.
async fn open(
    args: &Value,
    workspace: &Path,
    opener: &Arc<dyn Opener>,
) -> Result<Value, RemoteError> {
    let req = args.get("request").unwrap_or(args);
    let path = req
        .get("path")
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .ok_or_else(|| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: "`path` is required".to_owned(),
        })?;
    if let Some(app) = req
        .get("application")
        .or_else(|| args.get("application"))
        .and_then(Value::as_str)
        && app.trim().is_empty()
    {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: "`application` must not be empty".to_owned(),
        });
    }

    let reveal = match req
        .get("action")
        .or_else(|| args.get("action"))
        .and_then(Value::as_str)
    {
        None | Some("open") => false,
        Some("reveal") => true,
        Some(other) => {
            return Err(RemoteError::InvalidArguments {
                namespace: NAMESPACE.to_owned(),
                method: METHOD.to_owned(),
                message: format!("`action` must be `open` or `reveal`, got `{other}`"),
            });
        }
    };

    // The same two-layer containment check the host methods use, through the same helper: a path this method accepted
    // and `host.openPath` refused would be a boundary that depends on which name a client happened to call.
    let workspace = crate::e2b::host::execution_cwd(workspace);
    let resolved = crate::workspace::path::resolve(Some(&workspace), path);
    if !crate::workspace::path::contains(&workspace, &crate::workspace::path::normalize(&resolved))
    {
        return Err(RemoteError::Refused {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            reason: format!("`{path}` is outside the workspace"),
        });
    }
    if crate::e2b::host::e2b_active() {
        return refuse_unmapped_e2b_path(&workspace, path, &resolved).await;
    }
    if !resolved.exists() {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: format!("`{path}` does not exist"),
        });
    }
    // Canonicalised so a symlink inside the workspace cannot smuggle a target outside it past the lexical check above.
    let canonical =
        std::fs::canonicalize(&resolved).map_err(|error| RemoteError::Failed(error.to_string()))?;
    if !crate::workspace::path::contains(&workspace, &canonical) {
        return Err(RemoteError::Refused {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            reason: format!("`{path}` resolves outside the workspace"),
        });
    }

    let outcome = if reveal {
        opener.reveal(&canonical)
    } else {
        opener.open(&canonical)
    };
    outcome.map_err(RemoteError::Failed)?;

    Ok(serde_json::json!({
        "opened": true,
        "action": if reveal { "reveal" } else { "open" },
        // The canonical path rather than the caller's spelling: what was opened is what the host resolved, and echoing
        // the caller's spelling would let two different inputs claim the same outcome.
        "path": canonical.display().to_string(),
    }))
}

async fn refuse_unmapped_e2b_path(
    workspace: &Path,
    requested: &str,
    resolved: &Path,
) -> Result<Value, RemoteError> {
    let Some(world) = crate::e2b::host::current_world().await else {
        return Err(RemoteError::Failed(
            "E2B filesystem is unavailable".to_owned(),
        ));
    };
    let spelled = resolved.to_string_lossy();
    let listed = world
        .mount
        .fs
        .lstat(&spelled, None)
        .await
        .map_err(|error| RemoteError::Failed(error.to_string()))?;
    if listed.is_none() {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: format!("`{requested}` does not exist"),
        });
    }
    let canonical = world
        .mount
        .fs
        .resolve_target(&spelled, None)
        .await
        .map(|target| PathBuf::from(crate::e2b::E2BFileSystem::process_path(&target)))
        .unwrap_or_else(|_| resolved.to_path_buf());
    if !crate::workspace::path::contains(workspace, &canonical) {
        return Err(RemoteError::Refused {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            reason: format!("`{requested}` resolves outside the workspace"),
        });
    }
    Err(RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: METHOD.to_owned(),
        message: "Path has no verified Host path".to_owned(),
    })
}
