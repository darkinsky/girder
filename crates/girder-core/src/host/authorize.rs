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
