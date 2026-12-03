//! The `session_search` tool: finding something that was said in an earlier session.
//!
//! A session's context is finite and a long conversation is compacted, so a model that needs a detail from earlier has
//! nowhere to look. This gives it one: the session logs on disk, searched by content.
//!
//! # Why the result carries positions
//!
//! A hit that named only a session would leave the model to re-read the whole log to find the line. The sequence number
//! is what makes the answer usable, and it is also what a caller passes to a paged read.
//!
//! # Why the truncation is reported
//!
//! "No match" and "I stopped looking" are different facts. A model told the first stops; a model told the second asks a
//! narrower question. The bound is applied while scanning rather than after, so a broad query costs a bounded amount of
//! work.
//!
//! # Why this is separate from `grep`
//!
//! `grep` searches files on disk as files. This searches conversations as conversations: it knows what a message is,
//! filters by role, and reports a session sequence number rather than a byte offset. Folding them together would give
//! `grep` a scheme for reading sessions and this tool a grammar for matching bytes.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;

use crate::api::remote::SessionCatalog;
use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::session::query::{CatalogCatalogue, Kind, Query, Results};

/// How many hits one call returns before it stops and says so.
pub const DEFAULT_HITS: usize = 50;

/// Builds the `session_search` tool.
///
/// The root is the directory holding session logs, which the tool reads directly: a search that had to go through the
/// session catalog would need that catalog mounted, and a deployment without one would lose the tool entirely.
#[must_use]
pub fn session_search_tool(root: PathBuf) -> ToolDefinition {
    ToolDefinition::new(
        "session_search",
        "Searches earlier conversations for something that was said",
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Text to look for; omit to match everything" },
                "session": { "type": "string", "description": "Restrict to one session id" },
                "kind": {
                    "type": "string",
                    "enum": ["messages", "tools", "boundaries"],
                    "description": "Restrict to one sort of event"
                },
                "limit": { "type": "number", "description": "Maximum hits to return" }
            }
        }),
        Arc::new(move |args: serde_json::Value, _ctx: ToolRunContext| {
            let root = root.clone();
            Box::pin(async move { Ok(search(&args, &root)) })
        }),
    )
}

/// Builds `session_search` over the same catalog the Remote session methods use.
///
/// File search cannot see a SQLite catalog. This reads that catalog, including its stored working
/// directory and parent session when a query filters on them.
#[must_use]
pub fn session_search_catalog_tool(catalog: Arc<dyn SessionCatalog>) -> ToolDefinition {
    ToolDefinition::new(
        "session_search",
        "Searches earlier conversations for something that was said",
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Text to look for; omit to match everything" },
                "session": { "type": "string", "description": "Restrict to one session id" },
                "kind": {
                    "type": "string",
                    "enum": ["messages", "tools", "boundaries"],
                    "description": "Restrict to one sort of event"
                },
                "limit": { "type": "number", "description": "Maximum hits to return" }
            }
        }),
        Arc::new(move |args: serde_json::Value, _ctx: ToolRunContext| {
            let catalog = Arc::clone(&catalog);
            Box::pin(async move {
                let (query, limit) = query_from_args(&args);
                let catalogue: Arc<dyn crate::session::query::Catalogue> =
                    Arc::new(CatalogCatalogue::new(catalog));
                let results = crate::session::query::query(&catalogue, &query).await;
                Ok(ToolResult::text(render(&results, limit)))
            })
        }),
    )
}

fn query_from_args(args: &serde_json::Value) -> (Query, usize) {
    let limit = usize::try_from(
        args.get("limit")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_HITS as u64),
    )
    .unwrap_or(DEFAULT_HITS)
    .max(1);
    let query = Query::parse(
        args.get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
    );
    let query = Query {
        kind: args
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .and_then(Kind::from_wire)
            .filter(|kind| *kind != Kind::Any),
        session: args
            .get("session")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        limit: Some(limit),
        ..query
    };
    (query, limit)
}

fn search(args: &serde_json::Value, root: &std::path::Path) -> ToolResult {
    let (query, limit) = query_from_args(args);

    let results = crate::session::query::search_files(root, &query);
    ToolResult::text(render(&results, limit))
}

/// Renders a search result for a model.
fn render(results: &Results, limit: usize) -> String {
    if results.hits.is_empty() {
        // The scan count is included: "no match in 0 sessions" and "no match in 40" are different answers, and a
        // model deciding whether to broaden the query needs the difference.
        return format!(
            "no matches ({} session(s) searched)",
            results.sessions_scanned
        );
    }

    let mut out = String::new();
    for hit in &results.hits {
        // The session and sequence are what make a hit locatable; the text is what makes it recognisable.
        let _ = writeln!(
            out,
            "{}({}) {}: {}",
            hit.session,
            hit.seq,
            hit.kind,
            snippet(&crate::session::query::searchable_text(&hit.event))
        );
    }
    if results.truncated {
        let _ = write!(
            out,
            "\n(stopped after {limit} hits across {} session(s))\n",
            results.sessions_scanned
        );
    }
    out
}

/// One line of an event's text, bounded.
///
/// Truncated on a character boundary rather than a byte offset: a cut inside a multi-byte character would produce a
/// replacement character, and the snippet would look like the session was corrupt.
fn snippet(text: &str) -> String {
    // A tool result is rendered one line per hit, so a newline inside an excerpt would break the row.
    crate::session::query::excerpt(text, 160, true)
}
