//! The `webserver/authorize` bail.
//!
//! Upstream asks listeners before a matched route runs. A deny policy never reaches them. The first
//! listener that returns a [`WebAdmission`] wins. A listener that returns `None` declines, and no
//! answer leaves the carrier's own admission in place.

use serde::Serialize;

use super::webserver::{IndexInjection, WebAdmission, WebAuthPolicy};
use crate::Bail;
use crate::Waterfall;

/// The request a `webserver/authorize` listener sees.
///
/// Upstream passes the live request and the resolved policy as two bail arguments. This value keeps
/// both, because a bail event has one argument type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebAuthorizeRequest {
    /// The HTTP method.
    pub method: String,
    /// The pathname, without a query.
    pub path: String,
    /// The raw query, without the leading `?`.
    pub query: String,
    /// The `Authorization` header, when the caller presented one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    /// The policy of the matched route.
    pub policy: WebAuthPolicy,
}

/// First-decision admission for one matched HTTP route.
///
/// Upstream `webserver/authorize`.
pub struct WebserverAuthorize;

impl Bail for WebserverAuthorize {
    const NAME: &'static str = "webserver/authorize";
    type Args = WebAuthorizeRequest;
    type Out = WebAdmission;
}

/// The transport-neutral result of a webserver middleware waterfall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebserverDecision {
    /// Continue to the matched handler.
    Continue,
    /// Stop before the matched handler and write this response.
    Respond {
        /// HTTP status.
        status: u16,
        /// Plain-text response body.
        body: String,
    },
}

/// Metadata passed to `webserver/request` listeners.
///
/// The transport keeps ownership of the live HTTP request and response. Listeners can inspect the
/// stable request metadata and either call `next` or return a response from the waterfall.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebRequestArgs {
    /// The HTTP method.
    pub method: String,
    /// The pathname, without a query.
    pub path: String,
    /// The raw query, without the leading `?`.
    pub query: String,
    /// The `Authorization` header, when the caller presented one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
}

/// The `webserver/request` waterfall.
pub struct WebserverRequest;

impl Waterfall for WebserverRequest {
    const NAME: &'static str = "webserver/request";
    type Args = WebRequestArgs;
    type Out = WebserverDecision;
}

/// Metadata passed to `webserver/upgrade` listeners.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebUpgradeArgs {
    /// The HTTP method used for the upgrade.
    pub method: String,
    /// The pathname, without a query.
    pub path: String,
    /// The raw query, without the leading `?`.
    pub query: String,
    /// The `Authorization` header, when the caller presented one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    /// The admitted peer id, when this server verifies identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

/// The `webserver/upgrade` waterfall.
pub struct WebserverUpgrade;

impl Waterfall for WebserverUpgrade {
    const NAME: &'static str = "webserver/upgrade";
    type Args = WebUpgradeArgs;
    type Out = WebserverDecision;
}

/// Metadata passed to `webserver/index-inject` listeners for one index render.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebIndexInjectArgs {
    /// The request pathname that selected the index.
    pub path: String,
    /// The admitted peer id, when one is known to the transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

/// The `webserver/index-inject` waterfall.
///
/// The terminal returns the host's discovered rows. A listener can call `next` and append or
/// replace rows before the renderer consumes them.
pub struct WebserverIndexInject;

impl Waterfall for WebserverIndexInject {
    const NAME: &'static str = "webserver/index-inject";
    type Args = WebIndexInjectArgs;
    type Out = Vec<IndexInjection>;
}

/// One application entry contributed for startup printing or browser handoff.
///
/// Upstream `WebEntryUrl`. The URL may carry credentials supplied by its provider. `open` says
/// whether this entry is eligible for an automatic browser handoff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebEntryUrl {
    /// Output prefix, such as `girder web`.
    pub label: String,
    /// Complete entry URL.
    pub url: String,
    /// Whether the application may open this entry in a browser.
    pub open: bool,
}

/// The advertised server root passed to `webserver/entry-url` listeners.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebEntryUrlArgs {
    /// Advertised server base URL, without provider credentials.
    pub base_url: String,
}

/// The `webserver/entry-url` waterfall.
///
/// Upstream emits this synchronously and listeners append to a shared list. This waterfall starts
/// from an empty list. A listener calls `next` and then appends its own entry. No listener means
/// no entry: the server does not invent one.
pub struct WebserverEntryUrl;

impl Waterfall for WebserverEntryUrl {
    const NAME: &'static str = "webserver/entry-url";
    type Args = WebEntryUrlArgs;
    type Out = Vec<WebEntryUrl>;
}

/// Collects entry URLs for an advertised server root.
///
/// The terminal list is empty. Only listeners that append an entry contribute a line.
pub async fn collect_entry_urls(
    bus: &crate::EventBus,
    base_url: impl Into<String>,
) -> Vec<WebEntryUrl> {
    bus.waterfall::<WebserverEntryUrl, _>(
        WebEntryUrlArgs {
            base_url: base_url.into(),
        },
        |_| Box::pin(async { Vec::new() }),
    )
    .await
}

#[cfg(test)]
mod entry_url_tests {
    use super::{WebEntryUrl, WebserverEntryUrl, collect_entry_urls};

    #[tokio::test]
    async fn listeners_append_entries_and_an_empty_bus_invents_none() {
        let bus = crate::EventBus::new();
        let base = "http://127.0.0.1:9/".to_owned();
        let empty = collect_entry_urls(&bus, base.clone()).await;
        assert!(empty.is_empty());

        bus.on_waterfall::<WebserverEntryUrl, _>("test", crate::Order::Append, |args, next| {
            Box::pin(async move {
                let mut entries = next().await;
                entries.push(WebEntryUrl {
                    label: "girder web".to_owned(),
                    url: format!("{}?token=launch", args.base_url.trim_end_matches('/')),
                    open: true,
                });
                entries
            })
        });
        let entries = collect_entry_urls(&bus, base).await;
        assert_eq!(
            entries,
            vec![WebEntryUrl {
                label: "girder web".to_owned(),
                url: "http://127.0.0.1:9?token=launch".to_owned(),
                open: true,
            }]
        );
    }
}
