//! The `webserver/authorize` bail.
//!
//! Upstream asks listeners before a matched route runs. A deny policy never reaches them. The first
//! listener that returns a [`WebAdmission`] wins. A listener that returns `None` declines, and no
//! answer leaves the carrier's own admission in place.

use serde::Serialize;

use super::webserver::{WebAdmission, WebAuthPolicy};
use crate::Bail;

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
