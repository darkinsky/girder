//! The `session.search` Remote method: conversation history search over RPC.
//!
//! [`crate::session::query`] already answers "where did this happen" for a model through the
//! `session_search` tool. This exposes the same search to a remote client, and the two share the
//! matching rules on purpose: a client and a model that disagreed about whether an event matched
//! would be answering different questions about the same logs.
//!
//! # Why the root is a registration argument
//!
//! The directory of session logs belongs to the deployment, not to the query. Passing it in when the
//! registry is built means a client cannot name a directory to search — a `root` argument on the
//! method would let any caller read any log the process can open.
//!
//! # Why the response is a projection
//!
//! A hit's event is not returned as the event. The response carries the session, the position, the
//! type tag, and a bounded snippet: what a caller needs to decide whether to open the session. Sending
//! whole events would make a search a way to read a transcript in one call, which is a different
//! method with a different cost.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::session::query::{Kind, Query, Results};

/// The namespace `session.search` lives under.
const NAMESPACE: &str = "session";

/// The method name within [`NAMESPACE`].
const METHOD: &str = "search";

/// How many hits a call returns when the client does not say.
///
/// The same bound the `session_search` tool uses, so a client and a model that ask one question get
/// answers of the same size.
pub const DEFAULT_LIMIT: usize = 50;

/// How much of a hit's text the response carries.
///
/// A snippet rather than the whole event: a tool result can be an entire file, and a search whose
/// payload was the log itself would be a worse way to read a session than reading the session.
pub const MAX_TEXT_CHARS: usize = 200;

/// The arguments of `session.search`.
///
/// Every field is optional because the useful queries are bare: no text lists what happened, and no
/// session searches everything. Typed and `serde`-parsed rather than hand-read with `Value::get`, so
/// a wrong type names the field instead of silently defaulting.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchRequest {
    /// Case-insensitive text to look for; empty matches everything.
    ///
    /// Optional-and-nullable because a client that serialises every field sends `null` for the ones
    /// it is not using, and rejecting that would make the method unusable from a generated client.
    text: Option<String>,
    /// Restrict the search to one session id.
    session: Option<String>,
    /// One of `messages`, `tools`, or `boundaries`.
    kind: Option<String>,
    /// Maximum hits to return.
    limit: Option<u64>,
}

/// Maps the wire spelling of a kind onto the filter.
///
/// An unknown spelling is an error rather than "no filter": silently widening a request the caller
/// meant to narrow returns hits they did not ask for, and a client that sent the wrong word would
/// never learn it.
fn parse_kind(kind: Option<&str>) -> Result<Option<Kind>, RemoteError> {
    let Some(value) = kind else {
        return Ok(None);
    };
    // The spellings live in `session_query` so this layer and the tool layer cannot disagree about what a client is
    // allowed to send. This layer still refuses an unknown one, which is the difference between the two callers.
    Kind::from_wire(value)
        .map(Some)
        .ok_or_else(|| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: format!("`kind` must be one of messages, tools, boundaries; got `{value}`"),
        })
}

/// A hit's text, bounded and cut on a character boundary.
///
/// The cut position is found by walking `char_indices` to the limit, so it always lands between
/// characters. Slicing at a fixed byte offset would split a multi-byte character and put U+FFFD in
/// the response, which a reader sees as corrupt log data rather than as a truncated snippet — and
/// this search exists to be pointed at non-ASCII conversations.
fn snippet(text: &str) -> String {
    // A client renders each hit as a block, so a newline is retained: it is the message's shape, not a row separator.
    crate::session::query::excerpt(text, MAX_TEXT_CHARS, false)
}

/// Registers `session.search` over a session catalog.
///
/// The catalog is the same one `session.read` uses. A directory of compressed logs cannot answer a
/// deployment that stores sessions in SQLite, and filters on working directory, creation time, and
/// parent session are read from the catalog header.
pub fn register_session_query_catalog(
    registry: &mut RemoteRegistry,
    catalog: Arc<dyn crate::api::remote::SessionCatalog>,
) {
    registry.register(NAMESPACE, METHOD, move |call: RemoteCall| {
        let catalog = Arc::clone(&catalog);
        Box::pin(async move {
            let query = search_query(&call.args)?;
            let catalogue: Arc<dyn crate::session::query::Catalogue> =
                Arc::new(crate::session::query::CatalogCatalogue::new(catalog));
            let results = crate::session::query::query(&catalogue, &query).await;
            Ok(search_response(&results))
        })
    });
}

/// Registers `session.search` over the session logs under `root`.
///
/// A free function taking the registry, like the other `register_*` functions: the host decides
/// which capabilities exist, and a module that registered itself would make that decision for it.
pub fn register_session_query_methods(registry: &mut RemoteRegistry, root: &Path) {
    let root: PathBuf = root.to_path_buf();
    registry.register(NAMESPACE, METHOD, move |call: RemoteCall| {
        let root = root.clone();
        Box::pin(async move { search(&call.args, &root) })
    });
}

/// Runs one `session.search` call.
fn search(args: &Value, root: &Path) -> Result<Value, RemoteError> {
    let request: SearchRequest =
        serde_json::from_value(args.clone()).map_err(|error| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: error.to_string(),
        })?;

    let limit = request
        .limit
        .map_or(DEFAULT_LIMIT, |value| {
            // Saturating rather than truncating: a limit too large for this target means "every hit
            // that exists", and a wrapped value would silently bound a request that asked for none.
            usize::try_from(value).unwrap_or(usize::MAX)
        })
        // Zero hits is not a useful answer to any question a caller asks, and `truncated` would be
        // true for it, which reads as "there were matches but I stopped" — a claim the search never
        // established.
        .max(1);

    let query = Query::parse(request.text.unwrap_or_default());
    let query = Query {
        kind: parse_kind(request.kind.as_deref())?,
        session: request.session,
        limit: Some(limit),
        session_filters: parse_session_filters(args)?,
        ..query
    };

    // `search_files` is synchronous — it lists a directory and decompresses every session log it
    // finds — and blocking file work does not become non-blocking by being awaited. It is called
    // inline because it runs at a client's request pace rather than on the agent's step path, and
    // because moving it to `spawn_blocking` would need the root and the query moved across a thread
    // boundary only to hand back the same value. This is the known blocking point: if session
    // directories grow large enough that one call starves the executor, this is where to offload it.
    // A clause this build cannot evaluate is reported rather than ignored. Returning hits that
    // silently ignore `cwd` would answer "these are the sessions in that directory" when the
    // directory was never considered.
    let blocked = crate::session::query::unevaluable_filters(&query);
    if !blocked.is_empty() {
        return Ok(json!({
            "hits": [],
            "sessionsScanned": 0,
            "truncated": false,
            "code": "filter_unavailable",
            "message": format!(
                "this build cannot evaluate these session filters: {}; it records no session \
                 creation time, working directory or fork parent, so a result would not honour them",
                blocked.join(", ")
            ),
            "unavailableFilters": blocked,
        }));
    }
    let results: Results = crate::session::query::search_files(root, &query);
    Ok(search_response(&results))
}

fn search_query(args: &Value) -> Result<Query, RemoteError> {
    let request: SearchRequest =
        serde_json::from_value(args.clone()).map_err(|error| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: error.to_string(),
        })?;
    let limit = request
        .limit
        .map_or(DEFAULT_LIMIT, |value| {
            usize::try_from(value).unwrap_or(usize::MAX)
        })
        .max(1);
    let query = Query::parse(request.text.unwrap_or_default());
    Ok(Query {
        kind: parse_kind(request.kind.as_deref())?,
        session: request.session,
        limit: Some(limit),
        session_filters: parse_session_filters(args)?,
        ..query
    })
}

fn search_response(results: &Results) -> Value {
    let hits: Vec<Value> = results
        .hits
        .iter()
        .map(|hit| {
            json!({
                "session": hit.session,
                "seq": hit.seq,
                "kind": hit.kind,
                "text": snippet(&crate::session::query::searchable_text(&hit.event)),
            })
        })
        .collect();
    json!({
        "hits": hits,
        "sessionsScanned": results.sessions_scanned,
        "truncated": results.truncated,
    })
}

/// Reads the `sessionFilters` a caller sent.
///
/// Only `id` is accepted into the filter list. The other four clauses are parsed just far enough to
/// name themselves, so `unevaluable_filters` can report *which* one was refused rather than answering
/// "some filter is unavailable" against a query whose shape this build never saw.
///
/// Accepting them into the list and letting the search skip every row would be the worse choice: the
/// caller would receive zero hits and no indication that the zero came from the clause rather than
/// from the data.
fn parse_session_filters(
    args: &serde_json::Value,
) -> Result<Vec<crate::session::query_plan::SessionFilter>, RemoteError> {
    use crate::session::query_plan::SessionFilter;
    let Some(filters) = args
        .get("sessionFilters")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut parsed = Vec::with_capacity(filters.len());
    for filter in filters {
        let Some(object) = filter.as_object() else {
            return Err(RemoteError::InvalidArguments {
                namespace: NAMESPACE.to_owned(),
                method: METHOD.to_owned(),
                message: "each sessionFilters entry must be an object".to_owned(),
            });
        };
        // The discriminator is whichever known key is present. `id` is the only one this build can
        // evaluate; the rest are represented so the refusal can name them.
        for key in ["id", "cwd", "parent"] {
            let Some(values) = object.get(key) else {
                continue;
            };
            let Some(items) = values.as_array() else {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: METHOD.to_owned(),
                    message: format!("`{key}` must be an array"),
                });
            };
            let strings: Vec<String> = items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect();
            parsed.push(match key {
                "id" => SessionFilter::Id(strings),
                "cwd" => SessionFilter::Cwd(strings.into_iter().map(Some).collect()),
                _ => SessionFilter::Parent(strings.into_iter().map(Some).collect()),
            });
            break;
        }
        if let Some(range) = object.get("createdAt") {
            // The range's shape is not modelled: `SessionQueryRange` needs a validated pair, and a
            // clause this build refuses does not need one built. A zero-width range keeps the entry
            // present so the refusal names it.
            let _ = range;
            parsed.push(SessionFilter::CreatedAt(
                crate::session::query_plan::SessionQueryRange::new(None, None)
                    .unwrap_or_else(|_| unreachable!("an unbounded range is always valid")),
            ));
        }
    }
    Ok(parsed)
}
