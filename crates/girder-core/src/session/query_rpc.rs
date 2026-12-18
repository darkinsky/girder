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
//! A hit's event is not returned as the event. The wire shape matches upstream `SessionSearchValue`:
//! `{ items, hasMore }`. Each item is one session's best summary, `{ sessionId, snippet }`, ranked
//! the way the sqlite provider orders a session page: more matches, then a shorter document, then a
//! later timestamp, then session id. `hasMore` is whether more sessions matched than the page holds.
//! Sending one row per event would make a busy session crowd out every other conversation.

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

/// How many session summaries a call returns when the client does not say.
///
/// Upstream's `SESSION_SEARCH_RESULT_LIMIT`. A client `limit` can ask for fewer, and cannot raise
/// the page above this: the Host search method does not take a caller-chosen page size.
pub const DEFAULT_LIMIT: usize = super::top::SESSION_SEARCH_RESULT_LIMIT;

/// How much of a hit's text the response carries, in Unicode code points.
///
/// Upstream's `SESSION_SEARCH_SNIPPET_MAX_CODE_POINTS`. The snippet is a window around the match,
/// not the whole event: a tool result can be an entire file.
pub const MAX_TEXT_CHARS: usize = super::top::SESSION_SEARCH_SNIPPET_MAX_CODE_POINTS;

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
    /// Upstream names this `query`. `text` stays accepted so existing callers keep working.
    /// Optional-and-nullable because a client that serialises every field sends `null` for the ones
    /// it is not using, and rejecting that would make the method unusable from a generated client.
    #[serde(alias = "text")]
    query: Option<String>,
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

/// Refuses a query the Host search method would refuse before it touches an index.
fn bad_request(message: impl std::fmt::Display) -> RemoteError {
    RemoteError::Failed(format!("gateway/bad-request: {message}"))
}

/// The trimmed query, or an empty string when a caller asked only for a kind filter.
///
/// A missing query is `gateway/bad-request`, which is what upstream `normalizeSearchQuery` raises
/// for `""` and whitespace. An explicit `kind` without text stays a scan of that kind: the Host
/// method has no kind field, and dropping the filter would make `boundaries` search nothing.
fn resolve_text(request: &SearchRequest) -> Result<String, RemoteError> {
    match &request.query {
        Some(text) => super::top::normalize_search_query(text).map_err(bad_request),
        None if request.kind.is_some() => Ok(String::new()),
        None => Err(bad_request(super::top::SearchError::Empty)),
    }
}

/// How many session summaries this call may return.
///
/// Omitted means the Host page of 20. Zero is raised to one so `hasMore` is not the only thing a
/// caller receives. A larger request is capped at that page: the Host does not page past it.
fn session_page_limit(requested: Option<u64>) -> usize {
    match requested {
        None => DEFAULT_LIMIT,
        Some(value) => usize::try_from(value)
            .unwrap_or(usize::MAX)
            .max(1)
            .min(DEFAULT_LIMIT),
    }
}

/// Whitespace collapsed the way upstream `normalizeMarkedText` prepares a snippet.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::new();
    let mut spaced = false;
    for character in text.chars() {
        if character.is_whitespace() {
            if !out.is_empty() {
                spaced = true;
            }
        } else {
            if spaced {
                out.push(' ');
                spaced = false;
            }
            out.push(character);
        }
    }
    out
}

/// Index of the first case-insensitive match, in Unicode scalar values.
fn match_char_index(chars: &[char], query: &str) -> usize {
    let query: Vec<char> = query
        .chars()
        .map(|character| character.to_lowercase().next().unwrap_or(character))
        .collect();
    if query.is_empty() || query.len() > chars.len() {
        return 0;
    }
    let folded: Vec<char> = chars
        .iter()
        .copied()
        .map(|character| character.to_lowercase().next().unwrap_or(character))
        .collect();
    folded
        .windows(query.len())
        .position(|window| window == query.as_slice())
        .unwrap_or(0)
}

/// A snippet windowed around the match and bounded in Unicode scalar values.
///
/// Upstream `makeSnippet` then `truncateUnicodeCodePoints`. The window is what makes a match in the
/// middle of a long message visible; a prefix cut would show the greeting and hide the word.
fn make_snippet(text: &str, query: &str, max_chars: usize) -> String {
    let clean = collapse_whitespace(text);
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= max_chars {
        return clean;
    }
    if max_chars == 0 {
        return String::new();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let matched = match_char_index(&chars, query).min(chars.len() - 1);
    let mut start = matched.saturating_sub(max_chars / 3);
    let prefix = if start > 0 { "…" } else { "" };
    let mut suffix = "…";
    let mut content_length = max_chars - prefix.chars().count() - suffix.chars().count();
    if content_length < 1 {
        start = matched;
        suffix = "";
        content_length = max_chars.saturating_sub(prefix.chars().count());
    } else if matched >= start + content_length {
        start = matched + 1 - content_length;
    }
    let mut end = (start + content_length).min(chars.len());
    if end == chars.len() {
        suffix = "";
        content_length = max_chars.saturating_sub(prefix.chars().count());
        start = end.saturating_sub(content_length);
    }
    end = (start + content_length).min(chars.len());
    let body: String = chars[start..end].iter().collect();
    let window = format!("{prefix}{body}{suffix}");
    super::top::truncate_unicode_code_points(&window, max_chars)
}

/// How many times `needle` occurs in `haystack`, case-insensitively, without overlap.
///
/// The sqlite provider's `match_count`: the session whose best event mentions the query more often
/// ranks first. An empty needle matches every event and must not invent a count.
fn occurrence_count(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let haystack = haystack.to_lowercase();
    let needle = needle.to_lowercase();
    let mut count = 0;
    let mut start = 0;
    while let Some(found) = haystack[start..].find(&needle) {
        count += 1;
        let next = start + found + needle.len();
        if next <= start {
            break;
        }
        start = next;
        if start >= haystack.len() {
            break;
        }
    }
    count
}

/// One event that may become its session's summary.
struct RankedHit {
    session: String,
    snippet: String,
    match_count: usize,
    length: usize,
    time: u64,
    seq: u64,
}

/// Whether `candidate` should replace `current` as the session's best event.
///
/// Upstream's window: `match_count DESC, document_length ASC, time DESC, seq DESC`.
fn better_event(candidate: &RankedHit, current: &RankedHit) -> bool {
    (
        candidate.match_count,
        std::cmp::Reverse(candidate.length),
        candidate.time,
        candidate.seq,
    ) > (
        current.match_count,
        std::cmp::Reverse(current.length),
        current.time,
        current.seq,
    )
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
    let policy = registry.access_policy_slot();
    registry.register(NAMESPACE, METHOD, move |call: RemoteCall| {
        let catalog = Arc::clone(&catalog);
        let policy = std::sync::Arc::clone(&policy);
        Box::pin(async move {
            let (query, limit, messages_only) = prepared_search(&call.args)?;
            let catalogue: Arc<dyn crate::session::query::Catalogue> =
                Arc::new(crate::session::query::CatalogCatalogue::new(catalog));
            let results = crate::session::query::query(&catalogue, &query).await;
            let mut value = search_response(&results, &query.text, limit, messages_only);
            retain_visible_hits(&mut value, &policy, &call.peer);
            Ok(value)
        })
    });
}

/// Registers `session.search` over the session logs under `root`.
///
/// A free function taking the registry, like the other `register_*` functions: the host decides
/// which capabilities exist, and a module that registered itself would make that decision for it.
pub fn register_session_query_methods(registry: &mut RemoteRegistry, root: &Path) {
    let root: PathBuf = root.to_path_buf();
    let policy = registry.access_policy_slot();
    registry.register(NAMESPACE, METHOD, move |call: RemoteCall| {
        let root = root.clone();
        let policy = std::sync::Arc::clone(&policy);
        Box::pin(async move {
            let mut value = search(&call.args, &root)?;
            retain_visible_hits(&mut value, &policy, &call.peer);
            Ok(value)
        })
    });
}

/// Runs one `session.search` call.
fn search(args: &Value, root: &Path) -> Result<Value, RemoteError> {
    let (query, limit, messages_only) = prepared_search(args)?;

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
            "items": [],
            "hasMore": false,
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
    Ok(search_response(&results, &query.text, limit, messages_only))
}

/// The scan, the session-page size, and whether only conversation messages may become summaries.
///
/// The scan itself is unbounded. A per-event cap applied first would let one session's twentieth
/// message hide a better session that had not been opened yet, which is the opposite of a page of
/// session summaries.
fn prepared_search(args: &Value) -> Result<(Query, usize, bool), RemoteError> {
    let request: SearchRequest =
        serde_json::from_value(args.clone()).map_err(|error| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD.to_owned(),
            message: error.to_string(),
        })?;
    let text = resolve_text(&request)?;
    let kind = parse_kind(request.kind.as_deref())?;
    // The Host search only admits `user/message` and `assistant/message`. An explicit kind is this
    // build's narrower filter and is honoured instead.
    let messages_only = matches!(kind, None | Some(crate::session::query::Kind::Messages));
    let query = Query {
        text,
        kind: if messages_only {
            Some(crate::session::query::Kind::Messages)
        } else {
            kind
        },
        session: request.session,
        limit: None,
        session_filters: parse_session_filters(args)?,
    };
    Ok((query, session_page_limit(request.limit), messages_only))
}

fn retain_visible_hits(
    value: &mut Value,
    policy: &std::sync::RwLock<Option<std::sync::Arc<dyn crate::guard::access::Policy>>>,
    peer: &str,
) {
    let Some(hits) = value.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    hits.retain(|hit| {
        let Some(id) = hit
            .get("sessionId")
            .and_then(Value::as_str)
            .or_else(|| hit.get("session").and_then(Value::as_str))
        else {
            return true;
        };
        id.is_empty() || crate::api::remote::session_row_visible(policy, peer, "session/search", id)
    });
}

fn search_response(results: &Results, query: &str, limit: usize, messages_only: bool) -> Value {
    let mut best: Vec<RankedHit> = Vec::new();
    for hit in &results.hits {
        if messages_only && !matches!(hit.kind.as_str(), "user/message" | "assistant/message") {
            continue;
        }
        let text = crate::session::query::searchable_text(&hit.event);
        let ranked = RankedHit {
            session: hit.session.clone(),
            snippet: make_snippet(&text, query, MAX_TEXT_CHARS),
            match_count: occurrence_count(&text, query),
            length: text.chars().count(),
            time: hit.time,
            seq: hit.seq,
        };
        if let Some(existing) = best.iter_mut().find(|item| item.session == ranked.session) {
            if better_event(&ranked, existing) {
                *existing = ranked;
            }
        } else {
            best.push(ranked);
        }
    }
    // `session_id ASC` is the provider's last key, after the best event's own rank.
    best.sort_by(|left, right| {
        right
            .match_count
            .cmp(&left.match_count)
            .then(left.length.cmp(&right.length))
            .then(right.time.cmp(&left.time))
            .then(left.session.cmp(&right.session))
            .then(right.seq.cmp(&left.seq))
    });
    let has_more = best.len() > limit;
    let items: Vec<Value> = best
        .into_iter()
        .take(limit)
        .map(|hit| {
            json!({
                "sessionId": hit.session,
                "snippet": hit.snippet,
            })
        })
        .collect();
    json!({
        "items": items,
        "hasMore": has_more,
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
