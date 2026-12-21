//! `connectorAccounts` registry: the seven upstream connectors, one operation at a time.
//!
//! Upstream serves this from `ctx.connectorAccounts` (`packages/client/ui-connector-account`) fed
//! by `ctx.cliAccounts` and `ctx.mcpAccounts`. Girder has no Cordis loader, so the seven plugins
//! are registered here. A missing executable or MCP URL answers `connector/not-configured`. An MCP
//! connect without an OAuth client answers `connector/not-authorized` and does not pretend the
//! server was probed successfully. Downloads of pinned skills, `dws`, and `dws-skills.zip` run
//! only when `GIRDER_CONNECTOR_DOWNLOAD` is not `0`. A local archive is admitted when
//! `GIRDER_DINGTALK_ARCHIVE` or `GIRDER_DINGTALK_SKILLS_ZIP` points at a file whose digest matches
//! the pin; the zip is unpacked with the same path, symlink, and license checks as the download.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::perform::{self, Control, Guides, InstalledRelease, Release, Session, StaticGuides};
use super::present::{self, Kind, ResultView};
use super::upstream::{self, SkillSet, SkillsState};
use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::connector_oauth::{self, OAuthRegistry};
use crate::credentials::account::{CredentialRecord, CredentialSource, MemoryCredentialSource};

/// The namespace these methods register under.
pub const NAMESPACE: &str = "connectorAccounts";

const DOWNLOAD_CAP: u64 = 64 * 1024 * 1024;

struct Spec {
    kind: Kind,
    env: &'static str,
    mcp: bool,
}

const SPECS: &[Spec] = &[
    Spec {
        kind: Kind::Feishu,
        env: "GIRDER_FEISHU_BIN",
        mcp: false,
    },
    Spec {
        kind: Kind::Dingtalk,
        env: "GIRDER_DINGTALK_BIN",
        mcp: false,
    },
    Spec {
        kind: Kind::Wecom,
        env: "GIRDER_WECOM_BIN",
        mcp: false,
    },
    Spec {
        kind: Kind::Meeting,
        env: "GIRDER_TENCENT_MEETING_BIN",
        mcp: false,
    },
    Spec {
        kind: Kind::Linear,
        env: "GIRDER_LINEAR_MCP",
        mcp: true,
    },
    Spec {
        kind: Kind::Notion,
        env: "GIRDER_NOTION_MCP",
        mcp: true,
    },
    Spec {
        kind: Kind::Docs,
        env: "GIRDER_TENCENT_DOCS_MCP",
        mcp: true,
    },
];

/// Default hosted MCP URLs. Upstream plugin config defaults.
pub const LINEAR_URL: &str = "https://mcp.linear.app/mcp";
pub const NOTION_URL: &str = "https://mcp.notion.com/mcp";
pub const TENCENT_DOCS_URL: &str = "https://docs.qq.com/openapi/mcp";

/// System-prompt guidance. Upstream `GUIDANCE` in each MCP plugin.
#[must_use]
pub fn mcp_guidance(kind: Kind) -> Option<&'static str> {
    Some(match kind {
        Kind::Linear => {
            "Tools named `mcp__linear__*` come from the Linear plugin. In user-facing replies, call it the Linear plugin (Linear 插件 in Chinese), not MCP. If no `mcp__linear__*` tool appears in your tool list, Linear is not connected yet; ask the user to connect it on the Linear plugin page in Plugins."
        }
        Kind::Notion => {
            "Tools named `mcp__notion__*` come from the Notion plugin. In user-facing replies, call it the Notion plugin (Notion 插件 in Chinese), not MCP. If no `mcp__notion__*` tool appears in your tool list, Notion is not connected yet; ask the user to connect it on the Notion plugin page in Plugins."
        }
        Kind::Docs => {
            "Tools named `mcp__tencent-docs__*` come from the Tencent Docs plugin. In user-facing replies, call it the Tencent Docs plugin (腾讯文档插件 in Chinese), not MCP. If no `mcp__tencent-docs__*` tool appears in your tool list, Tencent Docs is not connected yet; ask the user to connect it on the Tencent Docs plugin page in Plugins."
        }
        _ => return None,
    })
}

/// Streamable HTTP registration for one connector MCP server.
///
/// Connector packages default `toolLoading` to `on-demand`: tools are listed after a restart and
/// stay out of the model tool list until `mcp__<name>__load_tools` loads them.
#[must_use]
pub fn mcp_server_description(kind: Kind, url: &str) -> Option<Value> {
    let key = mcp_credential_key(kind)?;
    Some(json!({
        "name": kind.short_name(),
        "transport": "streamable-http",
        "url": url,
        "oauth": { "credentialKey": key },
        "toolLoading": "on-demand",
    }))
}

/// Credential record key for one MCP connector. Upstream `credentialKey`.
#[must_use]
pub fn mcp_credential_key(kind: Kind) -> Option<String> {
    match kind {
        Kind::Linear | Kind::Notion | Kind::Docs => {
            Some(format!("mcp-client/{}", kind.short_name()))
        }
        _ => None,
    }
}

/// Locations the operator supplied. Tests build this with [`ConnectorConfig::bind`] instead of
/// the process environment.
#[derive(Clone)]
pub struct ConnectorConfig {
    bindings: BTreeMap<String, String>,
    skills_dirs: BTreeMap<String, PathBuf>,
    /// When set, a missing pin may be downloaded. Tests leave this off.
    pub download: bool,
    /// Local `dws` archive. Used instead of a download when the digest matches the pin.
    dws_archive: Option<PathBuf>,
    /// Local `dws-skills.zip`. Used instead of a download when the digest matches the pin.
    skills_zip: Option<PathBuf>,
    /// MCP registry a restart lists tools into. A fresh one is created when this is absent.
    mcp: Option<Arc<crate::mcp::Registry>>,
    /// Model tool registry that receives `mcp__<server>__load_tools` when a connector connects.
    tools: Option<Arc<crate::core::tools::ToolRegistry>>,
    credentials: Arc<dyn CredentialSource>,
    oauth: Arc<OAuthRegistry>,
}

impl Default for ConnectorConfig {
    fn default() -> Self {
        Self {
            bindings: BTreeMap::new(),
            skills_dirs: BTreeMap::new(),
            download: false,
            dws_archive: None,
            skills_zip: None,
            mcp: None,
            tools: None,
            credentials: Arc::new(MemoryCredentialSource::new()),
            oauth: Arc::new(OAuthRegistry::new()),
        }
    }
}

impl ConnectorConfig {
    /// Reads each connector's environment variable and keeps values the probe accepts.
    ///
    /// Downloads follow `GIRDER_CONNECTOR_DOWNLOAD` (`0` disables them; any other value, including
    /// an unset variable, allows them). Skill directories are `GIRDER_WECOM_SKILLS_DIR`,
    /// `GIRDER_TENCENT_MEETING_SKILLS_DIR`, and `GIRDER_DINGTALK_SKILLS_DIR`. A file at
    /// `GIRDER_DINGTALK_ARCHIVE` or `GIRDER_DINGTALK_SKILLS_ZIP` is admitted only when its digest
    /// matches the pin, which happens when that file is installed.
    #[must_use]
    pub fn from_env() -> Self {
        let mut config = Self {
            download: std::env::var("GIRDER_CONNECTOR_DOWNLOAD")
                .ok()
                .is_none_or(|value| value != "0"),
            ..Self::default()
        };
        for spec in SPECS {
            if let Some(value) = std::env::var(spec.env)
                .ok()
                .and_then(|raw| admit(spec, raw.trim()))
            {
                config
                    .bindings
                    .insert(spec.kind.package_name().to_owned(), value);
            }
        }
        for (key, var) in [
            ("wecom", "GIRDER_WECOM_SKILLS_DIR"),
            ("tencent-meeting", "GIRDER_TENCENT_MEETING_SKILLS_DIR"),
            ("dingtalk", "GIRDER_DINGTALK_SKILLS_DIR"),
        ] {
            if let Some(path) = std::env::var(var)
                .ok()
                .map(|raw| PathBuf::from(raw.trim()))
                .filter(|path| path.is_dir())
            {
                config.skills_dirs.insert(key.to_owned(), path);
            }
        }
        config.dws_archive = std::env::var("GIRDER_DINGTALK_ARCHIVE")
            .ok()
            .map(|raw| PathBuf::from(raw.trim()))
            .filter(|path| path.is_file());
        config.skills_zip = std::env::var("GIRDER_DINGTALK_SKILLS_ZIP")
            .ok()
            .map(|raw| PathBuf::from(raw.trim()))
            .filter(|path| path.is_file());
        config
    }

    /// Records one already-probed CLI path or MCP URL.
    #[must_use]
    pub fn bind(mut self, key: &str, value: impl Into<String>) -> Self {
        self.bindings.insert(key.to_owned(), value.into());
        self
    }

    /// Uses `source` for MCP grants and OAuth client-secret references.
    #[must_use]
    pub fn with_credentials(mut self, source: Arc<dyn CredentialSource>) -> Self {
        self.credentials = source;
        self
    }

    /// Uses `oauth` for MCP connect.
    #[must_use]
    pub fn with_oauth(mut self, oauth: Arc<OAuthRegistry>) -> Self {
        self.oauth = oauth;
        self
    }

    /// Uses a local `dws` archive instead of downloading one.
    #[must_use]
    pub fn with_dws_archive(mut self, path: impl Into<PathBuf>) -> Self {
        self.dws_archive = Some(path.into());
        self
    }

    /// Uses a local `dws-skills.zip` instead of downloading one.
    #[must_use]
    pub fn with_skills_zip(mut self, path: impl Into<PathBuf>) -> Self {
        self.skills_zip = Some(path.into());
        self
    }

    /// Lists connector MCP tools into `mcp`, and registers each server's on-demand loader on `tools`.
    #[must_use]
    pub fn with_mcp(
        mut self,
        mcp: Arc<crate::mcp::Registry>,
        tools: Option<Arc<crate::core::tools::ToolRegistry>>,
    ) -> Self {
        self.mcp = Some(mcp);
        self.tools = tools;
        self
    }

    /// Points one plugin's upstream files at a directory that is already on disk.
    #[must_use]
    pub fn with_skills_dir(mut self, plugin: &str, path: impl Into<PathBuf>) -> Self {
        self.skills_dirs.insert(plugin.to_owned(), path.into());
        self
    }

    /// The binding for `key`, when one was admitted.
    #[must_use]
    pub fn binding(&self, key: &str) -> Option<&str> {
        self.bindings.get(key).map(String::as_str)
    }

    /// OAuth registry this config runs connect against.
    #[must_use]
    pub fn oauth(&self) -> Arc<OAuthRegistry> {
        Arc::clone(&self.oauth)
    }

    /// Credential source MCP grants are stored in.
    #[must_use]
    pub fn credentials(&self) -> Arc<dyn CredentialSource> {
        Arc::clone(&self.credentials)
    }
}

struct AccountRt {
    kind: Kind,
    env: &'static str,
    mcp: bool,
    configured: bool,
    location: Option<PathBuf>,
    /// Streamable HTTP endpoint, when this account is an MCP connector.
    endpoint: Option<String>,
    session: Arc<Mutex<Session>>,
    skills_dir: Option<PathBuf>,
}

/// The accounts one registration serves.
pub struct Host {
    accounts: Vec<AccountRt>,
    wake: watch::Sender<u64>,
    download: bool,
    dws_archive: Option<PathBuf>,
    skills_zip: Option<PathBuf>,
    mcp: Arc<crate::mcp::Registry>,
    tools: Option<Arc<crate::core::tools::ToolRegistry>>,
    oauth: Arc<OAuthRegistry>,
    credentials: Arc<dyn CredentialSource>,
}

impl Host {
    /// Builds the seven accounts from `config`.
    #[must_use]
    pub fn new(config: &ConnectorConfig) -> Self {
        let (wake, _) = watch::channel(0);
        let accounts = SPECS
            .iter()
            .map(|spec| account_from(spec, config))
            .collect();
        let mcp = config
            .mcp
            .clone()
            .unwrap_or_else(|| Arc::new(crate::mcp::Registry::new()));
        Self {
            accounts,
            wake,
            download: config.download,
            dws_archive: config.dws_archive.clone(),
            skills_zip: config.skills_zip.clone(),
            mcp,
            tools: config.tools.clone(),
            oauth: Arc::clone(&config.oauth),
            credentials: Arc::clone(&config.credentials),
        }
    }

    fn bump(&self) {
        self.wake
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    /// Every account, in catalog order, as the Plugins page receives it.
    #[must_use]
    pub fn view(&self) -> Value {
        json!({
            "accounts": self.accounts.iter().map(|account| self.entry(account)).collect::<Vec<_>>(),
        })
    }

    fn entry(&self, account: &AccountRt) -> Value {
        self.refresh_mcp_grant(account);
        let session = lock_session(&account.session);
        let operation = session.live.as_ref().map(perform::Live::view);
        let display = present::display(
            account.kind,
            &session.account,
            operation.as_ref(),
            session.result.as_ref(),
            account.configured,
            account.env,
        );
        let mut value = json!({
            "key": account.kind.package_name(),
            "packageName": account.kind.package_name(),
            "configured": account.configured,
            "copy": present::section_copy(account.kind),
            "display": display,
        });
        if let Some(operation) = operation {
            let mut wire = json!({ "id": operation.id });
            if let Some(url) = operation.authorization_url {
                wire["authorizationUrl"] = json!(url);
            }
            value["operation"] = wire;
        }
        if let Some(result) = session.result.as_ref() {
            let mut wire = json!({ "id": result.id });
            if result.outcome == "succeeded" {
                if let Some(notice) = present::success_notice(account.kind, &result.kind) {
                    wire["notice"] = notice;
                }
            }
            value["result"] = wire;
        }
        if account.mcp {
            value["connection"] = self.connection_view(&session.account, account.kind);
        }
        value
    }

    fn connection_view(&self, account: &present::Account, kind: Kind) -> Value {
        let state = match account {
            present::Account::Mcp { state } => state,
            _ => {
                return json!({
                    "transport": "streamable-http",
                    "toolLoading": "on-demand",
                    "status": { "state": "waiting-authorization", "reason": "missing" },
                });
            }
        };
        let status = match state {
            present::McpLinkState::WaitingAuthorization { reason } => json!({
                "state": "waiting-authorization",
                "reason": reason.as_str(),
            }),
            present::McpLinkState::Connecting => json!({ "state": "connecting" }),
            present::McpLinkState::Connected { tools } => json!({
                "state": "connected",
                "toolCount": tools.len(),
            }),
            present::McpLinkState::Closed => json!({ "state": "closed" }),
            present::McpLinkState::Failed { reason, retryable } => json!({
                "state": "failed",
                "reason": reason,
                "retryable": retryable,
            }),
            present::McpLinkState::Disabled => json!({ "state": "disabled" }),
            present::McpLinkState::WaitingCredentials => json!({ "state": "waiting-credentials" }),
        };
        let mut value = json!({
            "transport": "streamable-http",
            "toolLoading": crate::mcp::ToolLoading::OnDemand.as_str(),
            "status": status,
        });
        if let present::McpLinkState::Connected { tools } = state {
            value["tools"] = json!(tools);
            if let Some(catalogue) = self.mcp.catalogue(kind.short_name()) {
                let catalog = crate::mcp::tools::on_demand_catalog(kind.short_name(), &catalogue);
                if !catalog.is_empty() {
                    value["catalog"] = json!(catalog);
                }
            }
        }
        value
    }

    fn refresh_mcp_grant(&self, account: &AccountRt) {
        if !account.mcp {
            return;
        }
        let Some(key) = mcp_credential_key(account.kind) else {
            return;
        };
        let grant = self.credentials.read_record(&key).ok().flatten().is_some();
        let mut session = lock_session(&account.session);
        if session.live.is_some() {
            return;
        }
        let present::Account::Mcp { state } = &mut session.account else {
            return;
        };
        match state {
            present::McpLinkState::WaitingAuthorization {
                reason: present::McpAuthReason::Missing,
            } if grant => {
                *state = present::McpLinkState::Closed;
            }
            present::McpLinkState::Connected { .. }
            | present::McpLinkState::Closed
            | present::McpLinkState::Failed { .. }
            | present::McpLinkState::Connecting
                if !grant =>
            {
                *state = present::McpLinkState::WaitingAuthorization {
                    reason: present::McpAuthReason::Missing,
                };
            }
            _ => {}
        }
    }

    /// Starts a check on each configured CLI account that is idle.
    pub fn refresh(&self) {
        for account in &self.accounts {
            if account.mcp || !account.configured {
                continue;
            }
            let idle = lock_session(&account.session).live.is_none();
            if idle {
                let _ = self.start_cli(account, "check");
            }
        }
    }

    /// Starts one page operation.
    ///
    /// # Errors
    ///
    /// Unknown account or operation, a missing executable or URL, a second operation, or an MCP
    /// action this process cannot carry out.
    pub fn start(&self, key: &str, operation: &str) -> Result<String, RemoteError> {
        let Some(account) = self
            .accounts
            .iter()
            .find(|account| account.kind.package_name() == key)
        else {
            return Err(failed(format!(
                "connector/not-registered: connectorAccounts: {key} is not registered"
            )));
        };
        if !present::operations(account.kind).contains(&operation) {
            return Err(failed(format!(
                "connector/unknown-operation: connectorAccounts: {key} has no page operation {operation}"
            )));
        }
        if !account.configured {
            let expected = if account.mcp {
                "an absolute http(s) MCP URL".to_owned()
            } else {
                format!(
                    "the absolute path of the `{}` executable",
                    present::program(account.kind)
                )
            };
            return Err(failed(format!(
                "connector/not-configured: {} is not configured; set {} to {expected}",
                account.kind.product(),
                account.env
            )));
        }
        if account.mcp {
            self.start_mcp(account, operation)
        } else {
            self.start_cli(account, operation)
        }
    }

    fn start_cli(&self, account: &AccountRt, operation: &str) -> Result<String, RemoteError> {
        let id = operation_id();
        let cancel = tokio_util::sync::CancellationToken::new();
        {
            let mut session = lock_session(&account.session);
            if session.live.is_some() {
                return Err(failed(format!(
                    "connector/busy: {}: another account operation is in progress",
                    account.kind.short_name()
                )));
            }
            session.result = None;
            session.live = Some(perform::Live {
                id: id.clone(),
                kind: operation.to_owned(),
                phase: "checking".to_owned(),
                cancellable_phases: present::cancellable_phases(account.kind),
                authorization_url: None,
                failure: None,
                cancel: cancel.clone(),
            });
        }
        self.bump();
        let session = Arc::clone(&account.session);
        let wake = self.wake.clone();
        let executable = account
            .location
            .clone()
            .unwrap_or_else(|| PathBuf::from(present::program(account.kind)));
        let kind = account.kind;
        let operation = operation.to_owned();
        let hosts = present::authorization_hosts(kind);
        let guides = self.guides_for(account);
        let release = self.release_for(account);
        std::thread::spawn(move || {
            let control = Control::new(
                executable,
                hosts,
                cancel.clone(),
                Arc::clone(&session),
                wake.clone(),
            );
            let mut guides = guides;
            let mut release = release;
            let worked = perform::perform(
                kind,
                &operation,
                &control,
                guides.as_mut(),
                release.as_mut(),
            );
            finish(&session, &cancel, worked.is_ok());
            wake.send_modify(|value| *value = value.wrapping_add(1));
        });
        Ok(id)
    }

    fn guides_for(&self, account: &AccountRt) -> Box<dyn Guides> {
        let set = match account.kind {
            Kind::Wecom => Some(upstream::WECOM_SKILLS),
            Kind::Meeting => Some(upstream::TMEET_SKILLS),
            _ => None,
        };
        let Some(set) = set else {
            return Box::new(StaticGuides(SkillsState::Installed));
        };
        if let Some(dir) = &account.skills_dir {
            return Box::new(StaticGuides(upstream::directory_state(dir)));
        }
        let directory =
            upstream::pin_directory(&cache_root(), account.kind.short_name(), set.sha256);
        Box::new(DownloadingGuides {
            directory,
            set,
            download: self.download,
            handle: tokio::runtime::Handle::try_current().ok(),
        })
    }

    fn release_for(&self, account: &AccountRt) -> Box<dyn Release> {
        if account.kind != Kind::Dingtalk {
            return Box::new(InstalledRelease);
        }
        let Some(location) = &account.location else {
            return Box::new(InstalledRelease);
        };
        let skills = dingtalk_skills_dir(account.skills_dir.as_deref());
        let skills_required =
            self.download || self.skills_zip.is_some() || account.skills_dir.is_some();
        if is_executable(location) && (!skills_required || skills.is_dir()) {
            return Box::new(InstalledRelease);
        }
        Box::new(DwsRelease {
            executable: location.clone(),
            skills,
            skills_dir_set: account.skills_dir.is_some(),
            download: self.download,
            archive: self.dws_archive.clone(),
            skills_zip: self.skills_zip.clone(),
            handle: tokio::runtime::Handle::try_current().ok(),
        })
    }

    fn start_mcp(&self, account: &AccountRt, operation: &str) -> Result<String, RemoteError> {
        let short = account.kind.short_name();
        match operation {
            "retry" => self.restart_mcp(account),
            "sign-out" => {
                let Some(key) = mcp_credential_key(account.kind) else {
                    return Err(failed("connector/not-authorized".to_owned()));
                };
                let grant = self.credentials.read_record(&key).ok().flatten().is_some();
                if !grant && !self.oauth.is_configured(short) {
                    return Err(failed(format!(
                        "connector/not-authorized: {} is configured, but this deployment has no OAuth client for `{operation}`",
                        account.kind.product()
                    )));
                }
                let _ = self.credentials.delete_record(&key);
                let name = account.kind.short_name();
                if self.mcp.status(name).is_some() {
                    let mcp = Arc::clone(&self.mcp);
                    let name = name.to_owned();
                    tokio::spawn(async move {
                        let _ = mcp.stop(&name).await;
                    });
                }
                let id = operation_id();
                let mut session = lock_session(&account.session);
                session.account = present::Account::Mcp {
                    state: present::McpLinkState::WaitingAuthorization {
                        reason: present::McpAuthReason::Missing,
                    },
                };
                session.live = None;
                session.result = Some(ResultView {
                    id: id.clone(),
                    kind: operation.to_owned(),
                    outcome: "succeeded",
                    failure: None,
                });
                drop(session);
                self.bump();
                Ok(id)
            }
            "connect" => {
                if !self.oauth.is_configured(short) {
                    return Err(failed(format!(
                        "connector/not-authorized: {} is configured, but this deployment has no OAuth client for `{operation}`",
                        account.kind.product()
                    )));
                }
                if lock_session(&account.session).live.is_some() {
                    return Err(failed(format!(
                        "connector/busy: {short}: another account operation is in progress"
                    )));
                }
                let Some(key) = mcp_credential_key(account.kind) else {
                    return Err(failed("connector/not-authorized".to_owned()));
                };
                let (flow, worker) = crate::mcp::oauth::start_connector_authorization(
                    &key,
                    short,
                    Arc::clone(&self.oauth),
                    Arc::clone(&self.credentials),
                )
                .map_err(failed)?;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut url = None;
                while std::time::Instant::now() < deadline {
                    url = flow.authorization_url();
                    if url.is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let Some(url) = url else {
                    if let Some(service) = crate::credentials::authorization::installed() {
                        service.cancel(&key);
                        service.unregister(&key);
                    }
                    return Err(failed(
                        "connector/not-authorized: MCP OAuth did not publish a browser URL"
                            .to_owned(),
                    ));
                };
                let id = operation_id();
                let cancel = tokio_util::sync::CancellationToken::new();
                {
                    let mut session = lock_session(&account.session);
                    if session.live.is_some() {
                        if let Some(service) = crate::credentials::authorization::installed() {
                            service.cancel(&key);
                            service.unregister(&key);
                        }
                        return Err(failed(format!(
                            "connector/busy: {short}: another account operation is in progress"
                        )));
                    }
                    session.result = None;
                    session.live = Some(perform::Live {
                        id: id.clone(),
                        kind: operation.to_owned(),
                        phase: "waiting-browser".to_owned(),
                        cancellable_phases: present::cancellable_phases(account.kind),
                        authorization_url: Some(url),
                        failure: None,
                        cancel: cancel.clone(),
                    });
                }
                self.bump();
                let session = Arc::clone(&account.session);
                let wake = self.wake.clone();
                let key_for_wait = key.clone();
                tokio::spawn(async move {
                    let mut finished = tokio::task::spawn_blocking(move || worker.join());
                    let outcome = tokio::select! {
                        () = cancel.cancelled() => {
                            if let Some(service) = crate::credentials::authorization::installed() {
                                service.cancel(&key_for_wait);
                            }
                            let _ = finished.await;
                            None
                        }
                        joined = &mut finished => match joined {
                            Ok(Ok(Ok(status))) => Some(status),
                            _ => None,
                        },
                    };
                    let cancelled = cancel.is_cancelled();
                    let ok = matches!(
                        outcome,
                        Some(crate::credentials::authorization::Status::Authorized)
                    );
                    {
                        let mut session = lock_session(&session);
                        let failure = session.live.as_ref().and_then(|live| live.failure.clone());
                        let id = session
                            .live
                            .as_ref()
                            .map(|live| live.id.clone())
                            .unwrap_or_default();
                        let op_kind = session
                            .live
                            .as_ref()
                            .map(|live| live.kind.clone())
                            .unwrap_or_else(|| "connect".to_owned());
                        session.live = None;
                        session.result = Some(ResultView {
                            id,
                            kind: op_kind,
                            outcome: if cancelled {
                                "cancelled"
                            } else if ok {
                                "succeeded"
                            } else {
                                "failed"
                            },
                            failure: if ok || cancelled { None } else { failure },
                        });
                        if ok {
                            session.account = present::Account::Mcp {
                                state: present::McpLinkState::Closed,
                            };
                        }
                    }
                    if let Some(service) = crate::credentials::authorization::installed() {
                        service.unregister(&key_for_wait);
                    }
                    wake.send_modify(|value| *value = value.wrapping_add(1));
                });
                Ok(id)
            }
            _ => Err(failed(format!(
                "connector/unknown-operation: connectorAccounts: {} has no page operation {operation}",
                account.kind.package_name()
            ))),
        }
    }

    fn restart_mcp(&self, account: &AccountRt) -> Result<String, RemoteError> {
        let short = account.kind.short_name();
        {
            let session = lock_session(&account.session);
            if session.live.is_some() {
                return Err(failed(format!(
                    "connector/busy: {short}: another account operation is in progress"
                )));
            }
            if let present::Account::Mcp {
                state:
                    present::McpLinkState::Failed {
                        retryable: false, ..
                    },
            } = &session.account
            {
                return Err(failed(format!(
                    "connector/unavailable: cleanup for {short} is incomplete; restart the Host"
                )));
            }
        }
        let Some(url) = account.endpoint.clone() else {
            return Err(failed(format!(
                "connector/not-configured: {} is not configured",
                account.kind.product()
            )));
        };
        let key = mcp_credential_key(account.kind).unwrap_or_default();
        let grant = self.credentials.read_record(&key).ok().flatten();
        let id = operation_id();
        if grant.is_none() {
            let mut session = lock_session(&account.session);
            session.live = None;
            session.result = Some(ResultView {
                id: id.clone(),
                kind: "retry".to_owned(),
                outcome: "succeeded",
                failure: None,
            });
            session.account = present::Account::Mcp {
                state: present::McpLinkState::WaitingAuthorization {
                    reason: present::McpAuthReason::Missing,
                },
            };
            drop(session);
            self.bump();
            return Ok(id);
        }
        let token = grant.as_ref().and_then(access_token);
        {
            let mut session = lock_session(&account.session);
            session.result = None;
            session.account = present::Account::Mcp {
                state: present::McpLinkState::Connecting,
            };
            session.live = Some(perform::Live {
                id: id.clone(),
                kind: "retry".to_owned(),
                phase: "connecting".to_owned(),
                cancellable_phases: &[],
                authorization_url: None,
                failure: None,
                cancel: tokio_util::sync::CancellationToken::new(),
            });
        }
        self.bump();
        let session = Arc::clone(&account.session);
        let wake = self.wake.clone();
        let mcp = Arc::clone(&self.mcp);
        let tools = self.tools.clone();
        let name = short.to_owned();
        tokio::spawn(async move {
            let headers = match token {
                Some(token) => {
                    let mut headers = std::collections::BTreeMap::new();
                    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
                    headers
                }
                None => std::collections::BTreeMap::new(),
            };
            let transport = match crate::mcp::http::Http::with_timeout(
                name.clone(),
                url,
                headers,
                Some(Duration::from_secs(20)),
            ) {
                Ok(http) => Arc::new(http),
                Err(_) => {
                    finish_mcp(
                        &session,
                        &wake,
                        present::McpLinkState::WaitingCredentials,
                        false,
                    );
                    return;
                }
            };
            if mcp.status(&name).is_some() {
                if mcp.stop(&name).await.is_err() {
                    finish_mcp(
                        &session,
                        &wake,
                        present::McpLinkState::Failed {
                            reason: "cleanup".to_owned(),
                            retryable: false,
                        },
                        false,
                    );
                    return;
                }
            }
            mcp.replace(name.clone(), transport);
            mcp.set_tool_loading(&name, crate::mcp::ToolLoading::OnDemand);
            if let Some(tools) = &tools {
                crate::mcp::tools::register_mcp_loader_for(tools, &mcp, &name);
            }
            match mcp.start(&name).await {
                Ok(catalogue) => {
                    let mut tools = catalogue.tools.keys().cloned().collect::<Vec<_>>();
                    tools.sort();
                    finish_mcp(
                        &session,
                        &wake,
                        present::McpLinkState::Connected { tools },
                        true,
                    );
                }
                Err(error) => {
                    let text = error.to_string();
                    let state = if text.contains("401")
                        || text.to_ascii_lowercase().contains("unauthorized")
                    {
                        present::McpLinkState::WaitingAuthorization {
                            reason: present::McpAuthReason::Rejected,
                        }
                    } else {
                        present::McpLinkState::Failed {
                            reason: "reconnect-disabled".to_owned(),
                            retryable: true,
                        }
                    };
                    finish_mcp(&session, &wake, state, false);
                }
            }
        });
        Ok(id)
    }

    /// Cancels a cancellable operation and waits for it to settle.
    ///
    /// # Errors
    ///
    /// The account is not registered. A finished or non-cancellable operation is ignored.
    pub async fn cancel(&self, key: &str, id: &str) -> Result<(), RemoteError> {
        let Some(account) = self
            .accounts
            .iter()
            .find(|account| account.kind.package_name() == key)
        else {
            return Err(failed(format!(
                "connector/not-registered: connectorAccounts: {key} is not registered"
            )));
        };
        let token = {
            let session = lock_session(&account.session);
            let Some(live) = session.live.as_ref() else {
                return Ok(());
            };
            if live.id != id || !live.can_cancel() {
                return Ok(());
            }
            live.cancel.clone()
        };
        {
            let mut session = lock_session(&account.session);
            if let Some(live) = session.live.as_mut() {
                live.phase = "cancelling".to_owned();
                live.authorization_url = None;
            }
        }
        token.cancel();
        self.bump();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if lock_session(&account.session).live.is_none() {
                return Ok(());
            }
            if tokio::time::Instant::now() > deadline {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn finish_mcp(
    session: &Mutex<Session>,
    wake: &watch::Sender<u64>,
    state: present::McpLinkState,
    ok: bool,
) {
    let mut session = lock_session_mutex(session);
    let live = session.live.take();
    let id = live
        .as_ref()
        .map(|live| live.id.clone())
        .unwrap_or_default();
    session.account = present::Account::Mcp { state };
    session.result = Some(ResultView {
        id,
        kind: "retry".to_owned(),
        outcome: if ok { "succeeded" } else { "failed" },
        failure: None,
    });
    drop(session);
    wake.send_modify(|value| *value = value.wrapping_add(1));
}

fn access_token(record: &CredentialRecord) -> Option<String> {
    if record.kind != "grant" {
        return None;
    }
    record
        .payload
        .pointer("/tokens/access_token")
        .or_else(|| record.payload.pointer("/token/access_token"))
        .or_else(|| record.payload.get("access_token"))
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty() && !token.contains(['\r', '\n']))
        .map(str::to_owned)
}

fn finish(session: &Mutex<Session>, cancel: &tokio_util::sync::CancellationToken, ok: bool) {
    let mut session = lock_session_mutex(session);
    let Some(live) = session.live.take() else {
        return;
    };
    let outcome = if cancel.is_cancelled() {
        "cancelled"
    } else if ok {
        "succeeded"
    } else {
        "failed"
    };
    session.result = Some(ResultView {
        id: live.id,
        kind: live.kind,
        outcome,
        failure: if outcome == "failed" {
            live.failure
        } else {
            None
        },
    });
}

fn account_from(spec: &Spec, config: &ConnectorConfig) -> AccountRt {
    let bound = config.bindings.get(spec.kind.package_name()).cloned();
    let (configured, location, endpoint) = if spec.mcp {
        (bound.is_some(), None, bound)
    } else if let Some(path) = bound {
        (true, Some(PathBuf::from(path)), None)
    } else if spec.kind == Kind::Dingtalk
        && (config.download || config.dws_archive.is_some())
        && upstream::host_dws_archive().is_some()
    {
        let file = upstream::dws_executable_name(std::env::consts::OS);
        let dir = cache_root().join("dingtalk").join(format!(
            "dws-{}-{}-{}",
            upstream::DWS_VERSION,
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        (true, Some(dir.join(file)), None)
    } else {
        (false, None, None)
    };
    let mut account = spec.kind.initial_account();
    if let present::Account::Wecom { skills, .. } | present::Account::Meeting { skills, .. } =
        &mut account
    {
        *skills = skills_state(spec.kind, config);
    }
    AccountRt {
        kind: spec.kind,
        env: spec.env,
        mcp: spec.mcp,
        configured,
        location,
        endpoint,
        session: Arc::new(Mutex::new(Session {
            account,
            live: None,
            result: None,
        })),
        skills_dir: config.skills_dirs.get(spec.kind.short_name()).cloned(),
    }
}

fn skills_state(kind: Kind, config: &ConnectorConfig) -> SkillsState {
    if let Some(dir) = config.skills_dirs.get(kind.short_name()) {
        return upstream::directory_state(dir);
    }
    let Some(set) = skill_set(kind) else {
        return SkillsState::Installed;
    };
    upstream::directory_state(&upstream::pin_directory(
        &cache_root(),
        kind.short_name(),
        set.sha256,
    ))
}

fn skill_set(kind: Kind) -> Option<SkillSet> {
    match kind {
        Kind::Wecom => Some(upstream::WECOM_SKILLS),
        Kind::Meeting => Some(upstream::TMEET_SKILLS),
        _ => None,
    }
}

struct DownloadingGuides {
    directory: PathBuf,
    set: SkillSet,
    download: bool,
    handle: Option<tokio::runtime::Handle>,
}

impl Guides for DownloadingGuides {
    fn state(&self) -> SkillsState {
        upstream::directory_state(&self.directory)
    }

    fn retry(&mut self) -> SkillsState {
        if self.directory.is_dir() {
            return SkillsState::Installed;
        }
        if !self.download {
            return SkillsState::Failed;
        }
        let Some(handle) = self.handle.clone() else {
            return SkillsState::Failed;
        };
        let set = self.set;
        let directory = self.directory.clone();
        let fetched = drive(
            &handle,
            async move { download_skills(&set, &directory).await },
        );
        if fetched.and_then(std::convert::identity).is_ok() {
            SkillsState::Installed
        } else {
            SkillsState::Failed
        }
    }
}

struct DwsRelease {
    executable: PathBuf,
    skills: PathBuf,
    skills_dir_set: bool,
    download: bool,
    archive: Option<PathBuf>,
    skills_zip: Option<PathBuf>,
    handle: Option<tokio::runtime::Handle>,
}

impl Release for DwsRelease {
    fn installed(&self) -> bool {
        let skills_required = self.download || self.skills_zip.is_some() || self.skills_dir_set;
        is_executable(&self.executable) && (!skills_required || self.skills.is_dir())
    }

    fn install(&mut self) -> Result<(), String> {
        if !is_executable(&self.executable) {
            self.install_executable()?;
        }
        let skills_required = self.download || self.skills_zip.is_some() || self.skills_dir_set;
        if skills_required && !self.skills.is_dir() {
            self.install_skills()?;
        }
        if self.installed() {
            Ok(())
        } else {
            Err("connector/not-configured: dws is not installed".to_owned())
        }
    }
}

impl DwsRelease {
    fn install_executable(&mut self) -> Result<(), String> {
        let Some(pin) = upstream::host_dws_archive() else {
            return Err(
                "connector/not-configured: this platform has no pinned dws archive".to_owned(),
            );
        };
        let bytes = self.asset_bytes(self.archive.clone(), pin)?;
        upstream::verify_asset(&bytes, pin)?;
        let name = upstream::dws_executable_name(std::env::consts::OS);
        let file = if upstream::is_zip(&bytes) || pin.name.ends_with(".zip") {
            upstream::unpack_executable_zip(&bytes, name)?
        } else {
            upstream::extract_named_file(&bytes, name)?
        };
        if let Some(dir) = self.executable.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|_| "connector/failed: could not create the dws directory".to_owned())?;
        }
        std::fs::write(&self.executable, file)
            .map_err(|_| "connector/failed: could not write dws".to_owned())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.executable, std::fs::Permissions::from_mode(0o755))
                .map_err(|_| "connector/failed: could not mark dws executable".to_owned())?;
        }
        Ok(())
    }

    fn install_skills(&mut self) -> Result<(), String> {
        if self.skills_dir_set {
            return Err(
                "connector/not-configured: skillsDir is not a directory of dws-skills.zip multi/"
                    .to_owned(),
            );
        }
        let pin = upstream::dws_skills_pin();
        let bytes = self.asset_bytes(self.skills_zip.clone(), pin)?;
        upstream::verify_asset(&bytes, pin)?;
        upstream::publish_skill_zip(&bytes, &self.skills)
    }

    fn asset_bytes(
        &self,
        local: Option<PathBuf>,
        pin: &'static upstream::AssetPin,
    ) -> Result<Vec<u8>, String> {
        if let Some(path) = local {
            return std::fs::read(&path)
                .map_err(|_| format!("connector/failed: could not read the local {}", pin.name));
        }
        if !self.download {
            return Err(format!(
                "connector/not-configured: {} is not installed; set GIRDER_CONNECTOR_DOWNLOAD or provide the pinned file",
                pin.name
            ));
        }
        let Some(handle) = self.handle.clone() else {
            return Err("connector/failed: dws download has no runtime".to_owned());
        };
        drive(&handle, async move { download_asset(pin).await })?
    }
}

fn dingtalk_skills_dir(configured: Option<&Path>) -> PathBuf {
    if let Some(dir) = configured {
        return dir.to_path_buf();
    }
    cache_root()
        .join("dingtalk")
        .join(format!("dws-skills-{}", upstream::DWS_VERSION))
}

fn drive<T: Send + 'static>(
    handle: &tokio::runtime::Handle,
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv()
        .map_err(|_| "connector/failed: the download runtime stopped".to_owned())
}

async fn download_skills(set: &SkillSet, directory: &Path) -> Result<(), String> {
    let prefixes = skill_prefixes();
    let mut last = "connector/failed: no skills URL".to_owned();
    for prefix in prefixes {
        let Ok(url) = upstream::archive_url(&prefix, &set.selection) else {
            continue;
        };
        match fetch_limited(&url, Duration::from_secs(120), DOWNLOAD_CAP).await {
            Ok(bytes) => match upstream::verify_skill_archive(&bytes, set) {
                Ok(files) => {
                    upstream::publish_files(&files, directory)?;
                    let parent = directory.parent().unwrap_or(directory);
                    if let Some(name) = directory.file_name().and_then(|name| name.to_str()) {
                        upstream::prune_other_pins(parent, name);
                    }
                    return Ok(());
                }
                Err(error) => last = error,
            },
            Err(error) => last = error,
        }
    }
    Err(last)
}

async fn download_asset(pin: &upstream::AssetPin) -> Result<Vec<u8>, String> {
    let mut last = "connector/failed: no release URL".to_owned();
    for prefix in upstream::DWS_RELEASE_URLS {
        if !upstream::skills_prefix_ok(prefix) {
            continue;
        }
        let url = format!(
            "{}/v{}/{}",
            prefix.trim_end_matches('/'),
            upstream::DWS_VERSION,
            pin.name
        );
        match fetch_limited(&url, Duration::from_secs(300), pin.bytes).await {
            Ok(bytes) if bytes.len() as u64 == pin.bytes => return Ok(bytes),
            Ok(_) => last = format!("connector/failed: {} has the wrong size", pin.name),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn skill_prefixes() -> Vec<String> {
    match std::env::var("GIRDER_UPSTREAM_SKILLS_URLS") {
        Ok(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        _ => vec![upstream::DEFAULT_SKILLS_URL.to_owned()],
    }
}

async fn fetch_limited(url: &str, timeout: Duration, max: u64) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") || url.contains([' ', '@']) {
        return Err(
            "connector/failed: the download URL is not HTTPS without credentials".to_owned(),
        );
    }
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|_| "connector/failed: could not build an HTTP client".to_owned())?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| "connector/failed: the download did not answer".to_owned())?;
    if !response.status().is_success() {
        return Err(format!(
            "connector/failed: the download returned HTTP {}",
            response.status()
        ));
    }
    if response.content_length().is_some_and(|len| len > max) {
        return Err("connector/failed: the download exceeds the pinned size".to_owned());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| "connector/failed: the download stopped".to_owned())?;
    if bytes.len() as u64 > max {
        return Err("connector/failed: the download exceeds the pinned size".to_owned());
    }
    Ok(bytes.to_vec())
}

#[allow(dead_code)]
async fn exchange_and_store(
    oauth: &OAuthRegistry,
    credentials: &Arc<dyn CredentialSource>,
    connector: &str,
    kind: Kind,
    code: &str,
) -> Result<(), String> {
    let token = oauth.exchange_code(connector, code).await?;
    let Some(key) = mcp_credential_key(kind) else {
        return Err("connector/not-authorized".to_owned());
    };
    let access = token
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if access.is_empty() {
        return Err("connector/not-authorized".to_owned());
    }
    credentials
        .write_record(
            &key,
            &CredentialRecord::grant(json!({
                "version": 1,
                "connector": connector,
                "token": token,
            })),
        )
        .map_err(|_| "connector/failed: the grant was not stored".to_owned())?;
    Ok(())
}

fn cache_root() -> PathBuf {
    if let Some(home) = std::env::var_os("DSH_HOME") {
        return PathBuf::from(home).join("cache");
    }
    if let Some(home) = std::env::var_os("GIRDER_HOME") {
        return PathBuf::from(home).join("cache");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".girder").join("cache");
    }
    std::env::temp_dir().join("girder-cache")
}

fn operation_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    format!(
        "{:016x}{:016x}",
        crate::now_millis(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn lock_session(session: &Mutex<Session>) -> std::sync::MutexGuard<'_, Session> {
    lock_session_mutex(session)
}

fn lock_session_mutex(session: &Mutex<Session>) -> std::sync::MutexGuard<'_, Session> {
    session
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Accepts a CLI path or MCP URL the way [`ConnectorConfig::from_env`] does.
///
/// `bind` records a value the caller already probed. This function is the probe.
#[must_use]
pub fn admit_location(package: &str, value: &str) -> Option<String> {
    let spec = SPECS
        .iter()
        .find(|spec| spec.kind.package_name() == package)?;
    admit(spec, value.trim())
}

fn admit(spec: &Spec, value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if spec.mcp {
        admit_mcp(value)
    } else {
        admit_cli(value)
    }
}

fn admit_cli(value: &str) -> Option<String> {
    let path = Path::new(value);
    if !path.is_absolute() || !is_executable(path) {
        return None;
    }
    Some(value.to_owned())
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

fn admit_mcp(value: &str) -> Option<String> {
    let absolute = value.starts_with("https://") || value.starts_with("http://");
    if absolute && !value.chars().any(char::is_whitespace) {
        Some(value.to_owned())
    } else {
        None
    }
}

fn failed(message: String) -> RemoteError {
    RemoteError::Failed(message)
}

fn prompt_mcp_slot() -> &'static Mutex<Option<Arc<crate::mcp::Registry>>> {
    static SLOT: std::sync::OnceLock<Mutex<Option<Arc<crate::mcp::Registry>>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Makes connector on-demand catalogs visible to [`contribute_prompts`].
///
/// The agent loop builds prompts from the process environment, which does not hold the live MCP
/// registry. The server calls this once with the registry restarts write into.
pub fn attach_prompt_mcp(registry: Arc<crate::mcp::Registry>) {
    *prompt_mcp_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
}

/// Registers `connectorAccounts.watch`, `start`, and `cancel` from the process environment.
pub fn register_connector_account_methods(registry: &mut RemoteRegistry) {
    let oauth = connector_oauth::global();
    let config = ConnectorConfig::from_env().with_oauth(Arc::clone(oauth));
    oauth.load_from_env(config.credentials().as_ref());
    register_connector_account_methods_with(registry, &config);
}

/// Registers the connector account methods against an explicit configuration.
pub fn register_connector_account_methods_with(
    registry: &mut RemoteRegistry,
    config: &ConnectorConfig,
) {
    let host = Arc::new(Host::new(config));
    let watched = Arc::clone(&host);
    registry.register_stream(NAMESPACE, "watch", move |open| {
        let host = Arc::clone(&watched);
        Box::pin(async move {
            let mut updates = host.wake.subscribe();
            host.refresh();
            loop {
                if !open.push(host.view()).await {
                    return;
                }
                tokio::select! {
                    () = open.cancel.cancelled() => return,
                    changed = updates.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
            }
        })
    });

    let started = Arc::clone(&host);
    registry.register(NAMESPACE, "start", move |call: RemoteCall| {
        let host = Arc::clone(&started);
        Box::pin(async move {
            let key = required(&call.args, "start", "key")?;
            let operation = required(&call.args, "start", "operation")?;
            host.start(&key, &operation).map(|id| Value::String(id))
        })
    });

    let cancelled = Arc::clone(&host);
    registry.register(NAMESPACE, "cancel", move |call: RemoteCall| {
        let host = Arc::clone(&cancelled);
        Box::pin(async move {
            let key = required(&call.args, "cancel", "key")?;
            let id = required(&call.args, "cancel", "id")?;
            host.cancel(&key, &id).await.map(|()| Value::Null)
        })
    });
}

fn required(args: &Value, method: &str, field: &str) -> Result<String, RemoteError> {
    let Some(value) = args.get(field).and_then(Value::as_str) else {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("{method} requires a non-empty {field} string"),
        });
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("{method} requires a non-empty {field} string"),
        });
    }
    Ok(value.to_owned())
}

/// Adds MCP naming guidance for connectors whose URL is configured, and CLI path context for
/// configured executables. Reads the process environment.
pub fn contribute_prompts(
    prompt: &mut crate::core::system_prompt::Registry,
    include_context: bool,
) {
    let mut config = ConnectorConfig::from_env();
    if let Some(mcp) = prompt_mcp_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        config.mcp = Some(mcp);
    }
    contribute_from(prompt, &config, include_context);
}

/// Same as [`contribute_prompts`] for an explicit configuration.
pub fn contribute_from(
    prompt: &mut crate::core::system_prompt::Registry,
    config: &ConnectorConfig,
    include_context: bool,
) {
    for spec in SPECS {
        let Some(binding) = config.binding(spec.kind.package_name()) else {
            continue;
        };
        if spec.mcp {
            if let Some(text) = mcp_guidance(spec.kind) {
                prompt.section(
                    crate::core::system_prompt::SectionSpec::new(
                        spec.kind.short_name(),
                        crate::core::system_prompt::section_order::MCP_SERVERS,
                        text,
                    )
                    .literal(),
                );
            }
            if let Some(mcp) = &config.mcp {
                let name = spec.kind.short_name();
                if mcp.tool_loading(name) == Some(crate::mcp::ToolLoading::OnDemand) {
                    if let Some(catalogue) = mcp.catalogue(name) {
                        let catalog = crate::mcp::tools::on_demand_catalog(name, &catalogue);
                        if !catalog.is_empty() {
                            prompt.section(
                                crate::core::system_prompt::SectionSpec::new(
                                    format!("{name}-tools"),
                                    crate::core::system_prompt::section_order::MCP_SERVERS,
                                    catalog,
                                )
                                .literal(),
                            );
                        }
                    }
                }
            }
            continue;
        }
        if !include_context {
            continue;
        }
        let text = super::context::cli_path_context_text(
            spec.kind.product(),
            present::program(spec.kind),
            binding,
            present::scripts(spec.kind),
            cfg!(windows),
        );
        let _ = prompt.context(
            crate::core::system_prompt::ContextSpec::new(
                format!("{}:cli", spec.kind.short_name()),
                crate::core::system_prompt::context_order::PLUGIN_CLIS,
                text,
            )
            .literal()
            .required(),
        );
    }
}

/// Registers packaged entry skills for connectors that are configured and, for downloaded guides,
/// whose pin directory is already present.
pub fn register_skills(registry: &crate::skill::Registry, config: &ConnectorConfig) {
    for spec in SPECS {
        if spec.mcp {
            continue;
        }
        let configured = config.binding(spec.kind.package_name()).is_some()
            || (spec.kind == Kind::Dingtalk && config.download);
        if !configured {
            continue;
        }
        let Some(raw) = entry_markdown(spec.kind) else {
            continue;
        };
        let Ok(entry) = upstream::read_entry(raw) else {
            continue;
        };
        let mut body = entry.body;
        match spec.kind {
            Kind::Feishu => {
                body.push_str(
                    "\n\nEmbedded lark-cli guides; open them with the skills read command given in the loaded skill.\n",
                );
            }
            Kind::Wecom | Kind::Meeting | Kind::Dingtalk => {
                if let Some(dir) = resource_dir(spec.kind, config) {
                    body.push_str(&format!("\n\nResource directory: {}\n", dir.display()));
                } else if spec.kind == Kind::Dingtalk {
                    let pin = upstream::dws_skills_pin();
                    body.push_str(&format!(
                        "\n\nPinned skills archive: {} ({} bytes). Download stays off unless GIRDER_CONNECTOR_DOWNLOAD is not 0.\n",
                        pin.name, pin.bytes
                    ));
                } else {
                    continue;
                }
            }
            _ => {}
        }
        let mut summary =
            crate::skill::Summary::new(entry.name, entry.description, spec.kind.short_name(), 100);
        summary.model_invocable = true;
        summary.user_invocable = true;
        let Some(definition) = crate::skill::Definition::new(summary, body) else {
            continue;
        };
        let mut provider = crate::skill::Static::new(spec.kind.short_name(), 100);
        provider.add(definition);
        let _ = registry.register(Arc::new(provider));
    }
}

fn entry_markdown(kind: Kind) -> Option<&'static str> {
    Some(match kind {
        Kind::Feishu => include_str!("entries/feishu.md"),
        Kind::Dingtalk => include_str!("entries/dingtalk.md"),
        Kind::Wecom => include_str!("entries/wecom.md"),
        Kind::Meeting => include_str!("entries/tencent-meeting.md"),
        _ => return None,
    })
}

fn resource_dir(kind: Kind, config: &ConnectorConfig) -> Option<PathBuf> {
    if let Some(dir) = config.skills_dirs.get(kind.short_name()) {
        return dir.is_dir().then(|| dir.clone());
    }
    if kind == Kind::Dingtalk {
        return materialized_dingtalk_skills(config);
    }
    let set = skill_set(kind)?;
    let dir = upstream::pin_directory(&cache_root(), kind.short_name(), set.sha256);
    dir.is_dir().then_some(dir)
}

fn materialized_dingtalk_skills(config: &ConnectorConfig) -> Option<PathBuf> {
    let dest = dingtalk_skills_dir(None);
    if dest.is_dir() {
        return Some(dest);
    }
    let path = config.skills_zip.as_ref()?;
    let bytes = std::fs::read(path).ok()?;
    upstream::verify_asset(&bytes, upstream::dws_skills_pin()).ok()?;
    upstream::publish_skill_zip(&bytes, &dest).ok()?;
    dest.is_dir().then_some(dest)
}
