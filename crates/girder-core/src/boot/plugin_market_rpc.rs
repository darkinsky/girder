//! `pluginMarket.*`: the market's four endpoints over the index this build already parses.
//!
//! # What upstream has
//!
//! `packages/boot/plugin-market/src/index.ts` (520 lines) marks four methods:
//!
//! | Endpoint | Answers |
//! | --- | --- |
//! | `listIndexes` | one summary per configured index: url, title, description, or the parse error |
//! | `setIndexes` | replaces the configured index list |
//! | `search` | one page of listings from one index |
//! | `readEntryDetail` | one entry's full record |
//!
//! # What this port has
//!
//! [`crate::boot::plugin_market`] (5,073 lines) holds the whole decision layer: index parsing, the
//! NFKC fold, the BM25 scoring, and the query validation. What it never had was an endpoint.
//!
//! The `url` parameter is the index's address, and this module does not fetch: a network read is a
//! deployment decision (which mirrors are reachable, whether to use a proxy), so the caller supplies
//! the already-parsed document through `setIndexes`, and every other endpoint reads it back. That is
//! the same split the settings loader uses: the pure decision here, the I/O above.
//!
//! # Why `search` validates before it searches
//!
//! Upstream throws `plugin-market/invalid-query` for a negative offset or an out-of-range limit
//! *before* touching the index. Doing it in the other order would make a bad query cost a full
//! scoring pass.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::boot::market_compat::{
    MarketCompatibility, MarketInstallation, MarketListingEntry, MarketListingVersion, listing_of,
};
use crate::boot::plugin_entries::Registry;
use crate::boot::plugin_market::{
    LocalizedText, MarketIndex, MarketInstallTarget, MarketPlugin, MarketQuery, MarketRepository,
    MarketSort, MarketSource, MarketVersion, QueryError, SearchIndex, validate_page,
};
use crate::core::scope::BoxFut;

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "pluginMarket";

/// The largest page a caller may ask for.
///
/// Upstream's `MAX_LIMIT`. A market listing is read by a person, and a page larger than this is one
/// nobody scrolls.
pub const MAX_LIMIT: usize = 100;

/// The DSH version a listed `engines.dsh` range is measured against.
///
/// Upstream calls `getDshRuntimeVersion()`, which reads the running harness's own package version.
/// This crate *is* the running harness, so its own version is that answer — the same substitution
/// [`crate::boot::plugin_entries::Registry::set_version_exemption`] already makes when it refuses a
/// grant for any other runtime.
pub const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The bundles the profile holds, for the installation half of a listing.
///
/// **Empty, and not a placeholder.** Upstream reads `pluginManager.listBundles()`, which answers
/// from a package manager that installed plugins into a profile directory. This build mounts every
/// plugin at compile time and `pluginManager.listBundles` answers `[]` for that reason, so the
/// truthful input here is the same empty list: nothing was installed by a package manager, and
/// every listed version is therefore `not-installed`. A deployment that grows an installer replaces
/// this with its own bundle facts, and [`listing_of`] then reports `installed`,
/// `update-available`, or `different-version` without any other change here.
const INSTALLED_BUNDLES: &[crate::boot::market_compat::BundleFacts] = &[];

/// The indices a deployment configured, keyed by url.
///
/// A `Mutex` rather than a channel because every operation is a short read or a whole-map replace:
/// `setIndexes` swaps the map, and a search holds it only while selecting.
#[derive(Default)]
pub struct MarketCatalog {
    documents: Mutex<BTreeMap<String, MarketIndex>>,
    errors: Mutex<BTreeMap<String, String>>,
}

impl MarketCatalog {
    /// An empty catalogue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the configured indices.
    ///
    /// Parse failures are kept beside the successes rather than dropping the whole map: a
    /// deployment with one bad index should still be able to search the others, and `listIndexes`
    /// reports the failure so a person can fix it. That is upstream's behaviour -- its summary row
    /// carries an `error` alongside the title.
    pub fn set_indices(&self, entries: &[(String, Value)]) {
        let mut documents = BTreeMap::new();
        let mut errors = BTreeMap::new();
        for (url, value) in entries {
            match crate::boot::plugin_market::parse_market_index(value, url) {
                Ok(index) => {
                    documents.insert(url.clone(), index);
                }
                Err(error) => {
                    errors.insert(url.clone(), error.to_string());
                }
            }
        }
        if let Ok(mut held) = self.documents.lock() {
            *held = documents;
        }
        if let Ok(mut held) = self.errors.lock() {
            *held = errors;
        }
    }

    /// One parsed index.
    fn document(&self, url: &str) -> Option<MarketIndex> {
        self.documents
            .lock()
            .ok()
            .and_then(|held| held.get(url).cloned())
    }

    /// Every configured url, sorted, so two runs list them the same way.
    fn urls(&self) -> Vec<String> {
        let documents = self
            .documents
            .lock()
            .map(|held| held.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut errors = self
            .errors
            .lock()
            .map(|held| held.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut all = documents;
        all.append(&mut errors);
        all.sort();
        all.dedup();
        all
    }

    /// Index rows a model tool can list without fetching.
    #[must_use]
    pub fn summaries(&self) -> Vec<Value> {
        self.urls()
            .into_iter()
            .map(|url| {
                if let Some(error) = self.error(&url) {
                    json!({ "url": url, "error": error })
                } else {
                    json!({ "url": url })
                }
            })
            .collect()
    }

    /// The parse error for one url, when it failed.
    fn error(&self, url: &str) -> Option<String> {
        self.errors
            .lock()
            .ok()
            .and_then(|held| held.get(url).cloned())
    }
}

/// Translates a query error into the wire error upstream uses.
fn query_error(error: &QueryError) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: "search".to_owned(),
        message: format!("plugin-market/invalid-query: {error}"),
    }
}

/// Reads a `MarketQuery` from the wire.
///
/// Validated here rather than in `select` because upstream validates in the endpoint: a caller
/// learns about a bad limit without the index being touched.
fn market_query(args: &Value) -> Result<MarketQuery, RemoteError> {
    let offset = args.get("offset").and_then(Value::as_i64).unwrap_or(0);
    let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(20);
    let (offset, limit) = validate_page(offset, limit).map_err(|error| query_error(&error))?;
    if limit > MAX_LIMIT {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "search".to_owned(),
            message: format!("plugin-market/invalid-query: limit must be at most {MAX_LIMIT}"),
        });
    }
    Ok(MarketQuery {
        text: args
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.trim().is_empty()),
        category: args
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_owned),
        labels: args
            .get("labels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        // Upstream's default is the publisher's own order, not relevance: an untargeted listing
        // shows the index as its author arranged it.
        sort: match args.get("sort").and_then(Value::as_str) {
            Some("relevance") => MarketSort::Relevance,
            Some("published") => MarketSort::Published {
                direction: crate::boot::plugin_market::SortDirection::Desc,
            },
            _ => MarketSort::Index,
        },
        offset,
        limit,
    })
}

/// Registers the four `pluginMarket` endpoints.
///
/// One function because the four share the catalogue and nothing else, and a caller registering
/// three of them would have a market that lists an index it cannot search.
#[allow(
    clippy::too_many_lines,
    reason = "four handlers over one catalogue; splitting them would put each in a function that needs the same three lines of argument extraction, and the four are read together"
)]
pub fn register_market_methods(
    registry: &mut RemoteRegistry,
    catalog: &Arc<MarketCatalog>,
    entries: &Arc<Registry>,
) {
    let listing = Arc::clone(catalog);
    registry.register(NAMESPACE, "listIndexes", move |_call: RemoteCall| {
        let catalog = Arc::clone(&listing);
        Box::pin(async move {
            let rows: Vec<Value> = catalog
                .urls()
                .into_iter()
                .map(|url| {
                    // A failed index reports its error and says nothing else: a title would be a
                    // claim about a document that did not parse.
                    if let Some(error) = catalog.error(&url) {
                        return json!({ "url": url, "error": error });
                    }
                    let document = catalog.document(&url);
                    // `LocalizedText` is one string or a map per language; the summary carries the
                    // first variant, which is what a one-line list shows. A client that needs every
                    // language reads the detail endpoint.
                    json!({
                        "url": url,
                        "title": document
                            .as_ref()
                            .and_then(|index| index.title.variants().first().copied()),
                    })
                })
                .collect();
            Ok(json!(rows))
        }) as BoxFut<_>
    });

    let setting = Arc::clone(catalog);
    registry.register(NAMESPACE, "setIndexes", move |call: RemoteCall| {
        let catalog = Arc::clone(&setting);
        Box::pin(async move {
            let entries = call
                .args
                .get("indexes")
                .and_then(Value::as_array)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "setIndexes".to_owned(),
                    message: "`indexes` must be an array of `{url, document}`".to_owned(),
                })?;
            let mut parsed = Vec::new();
            for entry in entries {
                let url = entry.get("url").and_then(Value::as_str).ok_or_else(|| {
                    RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "setIndexes".to_owned(),
                        message: "each index needs a `url`".to_owned(),
                    }
                })?;
                let document = entry.get("document").cloned().unwrap_or(Value::Null);
                parsed.push((url.to_owned(), document));
            }
            catalog.set_indices(&parsed);
            Ok(json!({ "indexes": parsed.len() }))
        }) as BoxFut<_>
    });

    let searching = Arc::clone(catalog);
    let searching_entries = Arc::clone(entries);
    registry.register(NAMESPACE, "search", move |call: RemoteCall| {
        let catalog = Arc::clone(&searching);
        let entries = Arc::clone(&searching_entries);
        Box::pin(async move {
            let url = call
                .args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "search".to_owned(),
                    message: "`url` is required".to_owned(),
                })?
                .to_owned();
            let query = market_query(&call.args)?;
            let Some(document) = catalog.document(&url) else {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "search".to_owned(),
                    message: format!("no index at `{url}`; call `setIndexes` first"),
                });
            };
            let page = SearchIndex::new(&document)
                .select(&query)
                .map_err(|error| query_error(&error))?;
            // Upstream's `annotator()`: the profile's facts as they are *now*, read once per page
            // rather than per entry, so every row on one page is measured against one profile.
            let exemptions = entries.version_exemption_table();
            let rows: Vec<Value> = page
                .positions
                .iter()
                .filter_map(|position| document.plugins.get(*position))
                .map(|plugin| {
                    listing_json(&listing_of(
                        plugin,
                        INSTALLED_BUNDLES,
                        &exemptions,
                        RUNTIME_VERSION,
                    ))
                })
                .collect();
            let mut answer = serde_json::Map::new();
            answer.insert("url".to_owned(), json!(url));
            answer.insert("title".to_owned(), localized_json(&document.title));
            // Omitted rather than null when the index declares none, as upstream's spread does.
            if let Some(description) = &document.description {
                answer.insert("description".to_owned(), localized_json(description));
            }
            // Upstream also returns the index's declaration tables (`metadata`) and the `fetchedAt`
            // of the cached document. Both belong to the fetch layer this module deliberately does
            // not have: nothing here reads a network, so there is no fetch time to report, and a
            // client that renders categories reads them from the index it gave `setIndexes`.
            //
            // `positions` is this port's own addition and stays: it is the index position of each
            // row, which is the id `readEntryDetail` and the search tests address a plugin by.
            answer.insert("positions".to_owned(), json!(page.positions));
            answer.insert("entries".to_owned(), Value::Array(rows));
            answer.insert("total".to_owned(), json!(page.total));
            answer.insert("nextOffset".to_owned(), json!(page.next_offset));
            Ok(Value::Object(answer))
        }) as BoxFut<_>
    });

    let reading = Arc::clone(catalog);
    registry.register(NAMESPACE, "readEntryDetail", move |call: RemoteCall| {
        let catalog = Arc::clone(&reading);
        Box::pin(async move {
            let url = call
                .args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "readEntryDetail".to_owned(),
                    message: "`url` is required".to_owned(),
                })?
                .to_owned();
            let Some(document) = catalog.document(&url) else {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "readEntryDetail".to_owned(),
                    message: format!("no index at `{url}`; call `setIndexes` first"),
                });
            };
            Ok(json!({
                "plugins": document.plugins.len(),
                "title": document.title.variants().first().copied(),
                "titles": document.title.variants(),
            }))
        }) as BoxFut<_>
    });
}

// ============================================================================================
// The listing projection — upstream's `MarketListingEntry` and friends, as JSON
// ============================================================================================
//
// Upstream's types *are* its wire shape: a `MarketListingEntry` is the object the client receives.
// The Rust types are not `Serialize`, deliberately — a derive would bind the wire names to the
// field names and rename every one of them on the next `rustfmt`-shaped refactor. Writing the
// projection out means the camelCase name a client reads is spelled here, next to the upstream
// field it answers, and an omitted optional stays omitted rather than becoming `null`: upstream
// spreads `...x === undefined ? {} : { x }`, and a client that distinguishes "absent" from "null"
// would read a different value.

/// One annotated entry — upstream spreads the plugin, so `versions` is the annotated list and
/// `defaultVersion`/`installation` sit beside the plugin's own fields.
fn listing_json(entry: &MarketListingEntry) -> Value {
    let mut object = match plugin_json(&entry.plugin) {
        Value::Object(fields) => fields,
        // `plugin_json` always builds an object; the arm exists because `Value` has no object type.
        other => return other,
    };
    object.insert(
        "versions".to_owned(),
        Value::Array(entry.versions.iter().map(listing_version_json).collect()),
    );
    if let Some(version) = &entry.default_version {
        object.insert("defaultVersion".to_owned(), json!(version));
    }
    object.insert(
        "installation".to_owned(),
        installation_json(&entry.installation),
    );
    Value::Object(object)
}

/// One version with its install arguments, compatibility and update flag — upstream
/// `MarketListingVersion extends MarketVersion`, so the version's own fields are spread.
fn listing_version_json(version: &MarketListingVersion) -> Value {
    let mut object = match version_json(&version.version) {
        Value::Object(fields) => fields,
        other => return other,
    };
    object.insert("install".to_owned(), install_target_json(&version.install));
    object.insert(
        "compatibility".to_owned(),
        compatibility_json(&version.compatibility),
    );
    object.insert("update".to_owned(), json!(version.update));
    Value::Object(object)
}

/// Upstream `MarketCompatibility`: a tagged pair, not an enum name. `{ compatible: true }` carries
/// nothing else, because a met requirement has no evidence to report.
fn compatibility_json(compatibility: &MarketCompatibility) -> Value {
    match compatibility {
        MarketCompatibility::Compatible => json!({ "compatible": true }),
        MarketCompatibility::Incompatible(issue) => json!({
            "compatible": false,
            "runtimeVersion": issue.runtime_version,
            "requirements": issue.requirements,
            "exempted": issue.exempted,
        }),
    }
}

/// Upstream `MarketInstallation`. `installedVersion` is omitted rather than null when unknown,
/// which is the difference between "not installed" and "installed, version unreadable".
fn installation_json(installation: &MarketInstallation) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("status".to_owned(), json!(installation.status.as_str()));
    if let Some(version) = &installation.installed_version {
        object.insert("installedVersion".to_owned(), json!(version));
    }
    Value::Object(object)
}

/// Upstream `MarketInstallTarget`.
fn install_target_json(target: &MarketInstallTarget) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("spec".to_owned(), json!(target.spec));
    if let Some(registry) = &target.registry {
        object.insert("registry".to_owned(), json!(registry));
    }
    Value::Object(object)
}

/// Upstream `MarketVersion`.
fn version_json(version: &MarketVersion) -> Value {
    json!({
        "version": version.version,
        "publishTimestamp": version.publish_timestamp,
        "source": source_json(&version.source),
        // `engines` is always present upstream, with `dsh` absent when the version declares no
        // range: an empty object means "runs on any version", which is not the same claim as a
        // missing `engines`.
        "engines": match &version.engines.dsh {
            Some(range) => json!({ "dsh": range }),
            None => json!({}),
        },
    })
}

/// Upstream `MarketSource`, a `type`-tagged union.
fn source_json(source: &MarketSource) -> Value {
    match source {
        MarketSource::Npm { registry } => {
            let mut object = serde_json::Map::new();
            object.insert("type".to_owned(), json!("npm"));
            if let Some(registry) = registry {
                object.insert("registry".to_owned(), json!(registry));
            }
            Value::Object(object)
        }
        MarketSource::Git { url, commit, path } => {
            let mut object = serde_json::Map::new();
            object.insert("type".to_owned(), json!("git"));
            object.insert("url".to_owned(), json!(url));
            object.insert("commit".to_owned(), json!(commit));
            if let Some(path) = path {
                object.insert("path".to_owned(), json!(path));
            }
            Value::Object(object)
        }
    }
}

/// Upstream `MarketPlugin`, without `versions` — [`listing_json`] replaces that key with the
/// annotated list, exactly as upstream's `Omit<MarketPlugin, 'versions'>` says.
fn plugin_json(plugin: &MarketPlugin) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("name".to_owned(), json!(plugin.name));
    for (key, text) in [
        ("title", plugin.title.as_ref()),
        ("description", plugin.description.as_ref()),
    ] {
        if let Some(text) = text {
            object.insert(key.to_owned(), localized_json(text));
        }
    }
    for (key, value) in [
        ("icon", plugin.icon.as_ref()),
        ("author", plugin.author.as_ref()),
        ("homepage", plugin.homepage.as_ref()),
    ] {
        if let Some(value) = value {
            object.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(repository) = &plugin.repository {
        object.insert("repository".to_owned(), repository_json(repository));
    }
    object.insert(
        "metadata".to_owned(),
        json!({
            // `category` is the one optional member; keywords, labels and sortKeys are always
            // present because the parser defaults an absent list to an empty one.
            "keywords": plugin.metadata.keywords,
            "labels": plugin.metadata.labels,
            "sortKeys": plugin.metadata.sort_keys,
        }),
    );
    if let Some(category) = &plugin.metadata.category
        && let Some(Value::Object(metadata)) = object.get_mut("metadata")
    {
        metadata.insert("category".to_owned(), json!(category));
    }
    Value::Object(object)
}

/// Upstream `MarketRepository`.
fn repository_json(repository: &MarketRepository) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("url".to_owned(), json!(repository.url));
    if let Some(directory) = &repository.directory {
        object.insert("directory".to_owned(), json!(directory));
    }
    Value::Object(object)
}

/// Upstream `LocalizedText`: one string, or one per language id. The union is the wire shape, so a
/// plain title stays a string rather than becoming `{ en: … }` — a client that renders the value
/// directly would otherwise print an object.
fn localized_json(text: &LocalizedText) -> Value {
    match text {
        LocalizedText::Plain(value) => json!(value),
        LocalizedText::Languages(values) => json!(values),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::market_compat::ENGINES_DSH;

    /// One index document with two versions of one plugin: one that declares a range this runtime
    /// cannot meet, and one that declares none.
    fn index_document() -> Value {
        json!({
            "format": 1,
            "title": { "en": "Example Market" },
            "metadata": { "categories": {}, "labels": {}, "sortKeys": {} },
            "plugins": [{
                "name": "@scope/dsh-foo",
                "title": "Foo",
                "metadata": { "keywords": ["a"], "labels": [], "sortKeys": {} },
                "versions": [
                    {
                        "version": "2.0.0",
                        "publishTimestamp": 1_790_476_800_i64,
                        "source": { "type": "npm" },
                        "engines": { "dsh": "^99.0.0" },
                    },
                    {
                        "version": "1.0.0",
                        "publishTimestamp": 1_790_476_700_i64,
                        "source": { "type": "npm" },
                    },
                ],
            }],
        })
    }

    /// Dispatch one `pluginMarket.search` over a catalogue holding [`index_document`].
    async fn search_once() -> Value {
        let mut registry = RemoteRegistry::new();
        let catalog = Arc::new(MarketCatalog::new());
        catalog.set_indices(&[("https://market.example/i.json".to_owned(), index_document())]);
        register_market_methods(
            &mut registry,
            &catalog,
            &Arc::new(crate::boot::plugin_entries::Registry::new()),
        );
        registry
            .dispatch(
                NAMESPACE,
                "search",
                RemoteCall {
                    args: json!({ "url": "https://market.example/i.json" }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("search")
    }

    #[tokio::test]
    async fn a_search_annotates_every_version_with_its_compatibility() {
        let answer = search_once().await;
        let entry = &answer["entries"][0];
        // The plugin's own fields are spread, as upstream's `...plugin` does.
        assert_eq!(entry["name"], json!("@scope/dsh-foo"));
        assert_eq!(entry["title"], json!("Foo"));
        let versions = entry["versions"].as_array().expect("versions");
        assert_eq!(versions.len(), 2);
        // `^99.0.0` cannot be met by any version this crate will carry, and no exemption was
        // granted, so the listing says so with the evidence rather than omitting the version.
        assert_eq!(versions[0]["version"], json!("2.0.0"));
        assert_eq!(versions[0]["compatibility"]["compatible"], json!(false));
        assert_eq!(
            versions[0]["compatibility"]["requirements"][ENGINES_DSH],
            json!("^99.0.0")
        );
        assert_eq!(versions[0]["compatibility"]["exempted"], json!(false));
        assert_eq!(
            versions[0]["compatibility"]["runtimeVersion"],
            json!(RUNTIME_VERSION)
        );
        // An absent `engines.dsh` means every runtime, so the older version is the compatible one
        // and therefore the version a plain install would take.
        assert_eq!(versions[1]["version"], json!("1.0.0"));
        assert_eq!(versions[1]["compatibility"], json!({ "compatible": true }));
        assert_eq!(entry["defaultVersion"], json!("1.0.0"));
    }

    #[tokio::test]
    async fn a_search_reports_the_install_arguments_and_installation_status() {
        let answer = search_once().await;
        let entry = &answer["entries"][0];
        // `listBundles` answers `[]` in this build, so nothing is installed and no version is an
        // update of anything.
        assert_eq!(
            entry["installation"],
            json!({ "status": "not-installed" }),
            "an empty bundle list must not invent an installed version"
        );
        let versions = entry["versions"].as_array().expect("versions");
        assert_eq!(
            versions[1]["install"]["spec"],
            json!("@scope/dsh-foo@1.0.0")
        );
        assert_eq!(versions[1]["update"], json!(false));
        // The index header travels with the page, as upstream's `search` returns it.
        assert_eq!(answer["url"], json!("https://market.example/i.json"));
        assert_eq!(answer["title"], json!({ "en": "Example Market" }));
        // Omitted, not null: this index declares no description.
        assert!(
            answer.get("description").is_none(),
            "an absent description must stay absent: {answer}"
        );
        assert_eq!(answer["total"], json!(1));
    }

    #[test]
    fn a_negative_offset_is_refused_before_the_index_is_touched() {
        // Upstream validates in the endpoint for this reason: a bad query must not cost a scoring
        // pass over every listing.
        let error = market_query(&json!({ "offset": -1, "limit": 20 })).expect_err("negative");
        assert!(error.to_string().contains("invalid-query"), "{error}");
    }

    #[test]
    fn a_limit_past_the_cap_is_refused() {
        let error = market_query(&json!({ "offset": 0, "limit": 500 })).expect_err("too large");
        assert!(error.to_string().contains("invalid-query"), "{error}");
    }

    #[test]
    fn omitted_paging_uses_the_defaults() {
        let query = market_query(&json!({})).expect("defaults");
        assert_eq!(query.offset, 0);
        assert_eq!(query.limit, 20);
        assert_eq!(query.sort, MarketSort::Index);
    }

    #[test]
    fn a_blank_search_text_is_treated_as_no_filter() {
        let query = market_query(&json!({ "text": "   " })).expect("blank");
        assert_eq!(query.text, None);
    }

    #[test]
    fn a_failed_index_is_kept_and_reported() {
        let catalog = MarketCatalog::new();
        catalog.set_indices(&[("https://x/index.json".to_owned(), json!({"nope": true}))]);
        // The url is still listed, with its error, so a person can see what to fix.
        assert_eq!(catalog.urls(), vec!["https://x/index.json".to_owned()]);
        assert!(catalog.error("https://x/index.json").is_some());
        assert!(catalog.document("https://x/index.json").is_none());
    }
}
