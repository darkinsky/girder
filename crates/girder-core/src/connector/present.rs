//! Plugins-page display for each connector account.
//!
//! Upstream `presentation.ts` in each CLI plugin, and `packages/mcp/mcp-account/src/account.ts`
//! for Linear, Notion, and Tencent Docs. The Host maps its own account view onto the page's
//! phases. Failure text is the plugin's guidance; the command and exit code are attached later
//! and are the only diagnostic items.

use serde_json::{Value, json};

use super::copy::{self, McpPhrases, Phrases};
use super::upstream::SkillsState;

/// Credential-free account the presenter reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Account {
    /// Feishu. `app_id` and `user_name` are set when a check has seen them.
    Feishu {
        /// Latest check.
        state: FeishuState,
        /// Linked app id.
        app_id: Option<String>,
        /// Signed-in user, when reported.
        user_name: Option<String>,
    },
    /// DingTalk. `profile` is the host-only `corp:user` selector and is never sent to the page.
    Dingtalk {
        /// Latest check.
        state: DingtalkState,
        /// Signed-in user.
        user_name: Option<String>,
        /// Organization name.
        corp_name: Option<String>,
        /// `corp_id:user_id` for sign-out. Not part of the page view.
        profile: Option<String>,
    },
    /// WeCom authorization and guide download.
    Wecom {
        /// Latest `auth show`.
        state: WecomState,
        /// Bound bot id.
        bot_id: Option<String>,
        /// Upstream guides.
        skills: SkillsState,
    },
    /// Tencent Meeting sign-in and guide download.
    Meeting {
        /// Latest `auth status`.
        state: MeetingState,
        /// User name once the server accepts the sign-in.
        user_name: Option<String>,
        /// Upstream guide.
        skills: SkillsState,
    },
    /// An MCP connector. The page follows this status, not a guessed probe.
    Mcp {
        /// Manager-shaped connection status.
        state: McpLinkState,
    },
}

/// Why a saved grant cannot be used. Upstream `McpAuthorizationReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpAuthReason {
    /// No grant is stored.
    Missing,
    /// The server rejected the grant.
    Rejected,
    /// The grant is missing a required scope.
    Scope,
    /// The grant expired.
    Expired,
    /// The grant does not match the current client settings.
    Binding,
}

impl McpAuthReason {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Rejected => "rejected",
            Self::Scope => "scope",
            Self::Expired => "expired",
            Self::Binding => "binding",
        }
    }
}

/// Connection status the Plugins page reads for Linear, Notion, and Tencent Docs.
///
/// The names match `packages/mcp/mcp-account` and the MCP manager. `Closed` is retryable.
/// `Failed` is retryable unless cleanup did not finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpLinkState {
    /// OAuth has no usable grant.
    WaitingAuthorization {
        /// Why.
        reason: McpAuthReason,
    },
    /// A restart is listing tools.
    Connecting,
    /// `initialize` and `tools/list` succeeded. Tools stay on demand.
    Connected {
        /// Raw tool names from the last list.
        tools: Vec<String>,
    },
    /// A grant may exist, and the session is not up. Retry starts it.
    Closed,
    /// The last restart failed.
    Failed {
        /// `reconnect-disabled` or `cleanup`.
        reason: String,
        /// Whether the page offers retry.
        retryable: bool,
    },
    /// The entry is switched off.
    Disabled,
    /// A credential the transport needs is absent.
    WaitingCredentials,
}

/// Feishu account states. Upstream `FeishuAccountState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeishuState {
    /// Before the first check.
    Unchecked,
    /// The CLI has no app.
    Unconfigured,
    /// An app is linked and the user is signed out.
    SignedOut,
    /// The CLI could not verify the sign-in.
    Unverified,
    /// Signed in.
    Connected,
}

/// DingTalk account states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DingtalkState {
    /// Before the first check.
    Unchecked,
    /// `dws` is not on disk and the download did not finish.
    NotInstalled,
    /// Signed out.
    SignedOut,
    /// `dws` cannot judge the local sign-in.
    Unverified,
    /// Signed in.
    Connected,
}

/// WeCom authorization states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WecomState {
    /// Before the first check.
    Unchecked,
    /// `auth show` said unauthorized.
    Unauthorized,
    /// `auth show` said authorized.
    Authorized,
}

/// Tencent Meeting sign-in states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingState {
    /// Before the first check.
    Unchecked,
    /// Not logged in, or the refresh token is expired.
    SignedOut,
    /// Logged in, but the server did not return a user name.
    Unverified,
    /// Signed in and named.
    Connected,
}

/// The operation the page is watching, if one is running.
#[derive(Clone, Debug)]
pub struct OperationView {
    /// Operation id.
    pub id: String,
    /// Page operation name.
    pub kind: String,
    /// Current phase, including `checking` and `cancelling`.
    pub phase: String,
    /// Whether cancel will be honored.
    pub cancellable: bool,
    /// Authorization page, when one was accepted.
    pub authorization_url: Option<String>,
}

/// The last finished operation.
#[derive(Clone, Debug)]
pub struct ResultView {
    /// Operation id.
    pub id: String,
    /// Page operation name.
    pub kind: String,
    /// `succeeded`, `cancelled`, or `failed`.
    pub outcome: &'static str,
    /// Last command, only when `outcome` is `failed`.
    pub failure: Option<FailureView>,
}

/// Last command of a failed operation. Output is not included.
#[derive(Clone, Debug)]
pub struct FailureView {
    /// Plugin command id, such as `auth-status`.
    pub command: String,
    /// Exit code, or `None` when the process yielded none.
    pub exit_code: Option<i32>,
}

/// Which connector is being presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `@deepseek-ai/dsh-feishu`.
    Feishu,
    /// `@deepseek-ai/dsh-dingtalk`.
    Dingtalk,
    /// `@deepseek-ai/dsh-wecom`.
    Wecom,
    /// `@deepseek-ai/dsh-tencent-meeting`.
    Meeting,
    /// `@deepseek-ai/dsh-linear`.
    Linear,
    /// `@deepseek-ai/dsh-notion`.
    Notion,
    /// `@deepseek-ai/dsh-tencent-docs`.
    Docs,
}

impl Kind {
    /// npm package name, which is also the account key.
    #[must_use]
    pub fn package_name(self) -> &'static str {
        match self {
            Self::Feishu => "@deepseek-ai/dsh-feishu",
            Self::Dingtalk => "@deepseek-ai/dsh-dingtalk",
            Self::Wecom => "@deepseek-ai/dsh-wecom",
            Self::Meeting => "@deepseek-ai/dsh-tencent-meeting",
            Self::Linear => "@deepseek-ai/dsh-linear",
            Self::Notion => "@deepseek-ai/dsh-notion",
            Self::Docs => "@deepseek-ai/dsh-tencent-docs",
        }
    }

    /// Short name used in errors and runtime-context ids.
    #[must_use]
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Dingtalk => "dingtalk",
            Self::Wecom => "wecom",
            Self::Meeting => "tencent-meeting",
            Self::Linear => "linear",
            Self::Notion => "notion",
            Self::Docs => "tencent-docs",
        }
    }

    /// Product name in runtime context.
    #[must_use]
    pub fn product(self) -> &'static str {
        match self {
            Self::Feishu => "Feishu",
            Self::Dingtalk => "DingTalk",
            Self::Wecom => "WeCom",
            Self::Meeting => "Tencent Meeting",
            Self::Linear => "Linear",
            Self::Notion => "Notion",
            Self::Docs => "Tencent Docs",
        }
    }

    /// Initial account before the first check.
    #[must_use]
    pub fn initial_account(self) -> Account {
        match self {
            Self::Feishu => Account::Feishu {
                state: FeishuState::Unchecked,
                app_id: None,
                user_name: None,
            },
            Self::Dingtalk => Account::Dingtalk {
                state: DingtalkState::Unchecked,
                user_name: None,
                corp_name: None,
                profile: None,
            },
            Self::Wecom => Account::Wecom {
                state: WecomState::Unchecked,
                bot_id: None,
                skills: SkillsState::Failed,
            },
            Self::Meeting => Account::Meeting {
                state: MeetingState::Unchecked,
                user_name: None,
                skills: SkillsState::Failed,
            },
            Self::Linear | Self::Notion | Self::Docs => Account::Mcp {
                state: McpLinkState::WaitingAuthorization {
                    reason: McpAuthReason::Missing,
                },
            },
        }
    }
}

/// Fixed section copy.
#[must_use]
pub fn section_copy(kind: Kind) -> Value {
    match kind {
        Kind::Feishu => cli_copy(copy::feishu()),
        Kind::Dingtalk => cli_copy(copy::dingtalk()),
        Kind::Wecom => cli_copy(copy::wecom()),
        Kind::Meeting => cli_copy(copy::tencent_meeting()),
        Kind::Linear => mcp_copy(copy::linear()),
        Kind::Notion => mcp_copy(copy::notion()),
        Kind::Docs => mcp_copy(copy::tencent_docs()),
    }
}

fn cli_copy(text: &Phrases) -> Value {
    json!({
        "title": text.text("section.title", &[]),
        "hint": text.text("hint", &[]),
        "activation": {
            "title": text.text("activation.title", &[]),
            "body": text.text("activation.body", &[]),
            "connect": text.text("action.connect", &[]),
        }
    })
}

fn mcp_copy(text: &McpPhrases) -> Value {
    json!({
        "title": text.text(&["title"]),
        "hint": copy::mcp_shared().text("hostBrowser", &[]),
        "activation": {
            "title": text.text(&["activation", "title"]),
            "body": text.text(&["activation", "body"]),
            "connect": text.text(&["connect"]),
        }
    })
}

/// Notice shown after a successful page operation, when the plugin defines one.
#[must_use]
pub fn success_notice(kind: Kind, operation: &str) -> Option<Value> {
    let cli = |phrases: &Phrases, key: &str| Some(phrases.text(key, &[]));
    match (kind, operation) {
        (Kind::Feishu, "link-app") => cli(copy::feishu(), "notice.app-linked"),
        (Kind::Feishu, "sign-in") => cli(copy::feishu(), "notice.connected"),
        (Kind::Feishu, "sign-out") => cli(copy::feishu(), "notice.signed-out"),
        (Kind::Dingtalk, "sign-in") => cli(copy::dingtalk(), "notice.connected"),
        (Kind::Dingtalk, "sign-out") => cli(copy::dingtalk(), "notice.signed-out"),
        (Kind::Wecom, "connect") => cli(copy::wecom(), "notice.connected"),
        (Kind::Meeting, "sign-in") => cli(copy::tencent_meeting(), "notice.connected"),
        (Kind::Meeting, "sign-out") => cli(copy::tencent_meeting(), "notice.signed-out"),
        (Kind::Linear, "connect") => Some(copy::linear().text(&["notice", "connected"])),
        (Kind::Linear, "sign-out") => Some(copy::linear().text(&["notice", "signedOut"])),
        (Kind::Notion, "connect") => Some(copy::notion().text(&["notice", "connected"])),
        (Kind::Notion, "sign-out") => Some(copy::notion().text(&["notice", "signedOut"])),
        (Kind::Docs, "connect") => Some(copy::tencent_docs().text(&["notice", "connected"])),
        (Kind::Docs, "sign-out") => Some(copy::tencent_docs().text(&["notice", "signedOut"])),
        _ => None,
    }
}

/// Page operations a button may start.
#[must_use]
pub fn operations(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Feishu => &["check", "link-app", "sign-in", "sign-out"],
        Kind::Dingtalk | Kind::Meeting => &["check", "sign-in", "sign-out"],
        Kind::Wecom => &["check", "connect"],
        Kind::Linear | Kind::Notion | Kind::Docs => &["connect", "sign-out", "retry"],
    }
}

/// Phases in which the page may cancel. `checking` and `cancelling` are never cancellable.
#[must_use]
pub fn cancellable_phases(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Feishu => &["configuring", "authorizing"],
        Kind::Dingtalk => &["downloading", "authorizing"],
        Kind::Wecom | Kind::Meeting => &["authorizing"],
        Kind::Linear | Kind::Notion | Kind::Docs => &["waiting-browser"],
    }
}

/// Authorization hosts. Empty for MCP connectors; their links come from the OAuth client.
#[must_use]
pub fn authorization_hosts(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Feishu => &["feishu.cn", "larksuite.com"],
        Kind::Dingtalk => &["login.dingtalk.com"],
        Kind::Wecom => &["work.weixin.qq.com"],
        Kind::Meeting => &["meeting.tencent.com"],
        Kind::Linear | Kind::Notion | Kind::Docs => &[],
    }
}

/// CLI program name.
#[must_use]
pub fn program(kind: Kind) -> &'static str {
    match kind {
        Kind::Feishu => "lark-cli",
        Kind::Dingtalk => "dws",
        Kind::Wecom => "wecom-cli",
        Kind::Meeting => "tmeet",
        Kind::Linear | Kind::Notion | Kind::Docs => "mcp",
    }
}

/// Whether the skill's scripts invoke the CLI by name.
#[must_use]
pub fn scripts(kind: Kind) -> bool {
    matches!(kind, Kind::Dingtalk | Kind::Wecom)
}

/// The section body for the current view.
#[must_use]
pub fn display(
    kind: Kind,
    account: &Account,
    operation: Option<&OperationView>,
    result: Option<&ResultView>,
    configured: bool,
    env_name: &str,
) -> Value {
    if !configured {
        return unavailable_unconfigured(kind, env_name);
    }
    let display = match kind {
        Kind::Feishu => present_feishu(account, operation, result),
        Kind::Dingtalk => present_dingtalk(account, operation, result),
        Kind::Wecom => present_wecom(account, operation, result),
        Kind::Meeting => present_meeting(account, operation, result),
        Kind::Linear => present_mcp(copy::linear(), account, operation, result),
        Kind::Notion => present_mcp(copy::notion(), account, operation, result),
        Kind::Docs => present_mcp(copy::tencent_docs(), account, operation, result),
    };
    attach_failure(display, result)
}

fn unavailable_unconfigured(kind: Kind, env_name: &str) -> Value {
    let en = format!("{} is not configured; set {env_name}", kind.product());
    let zh = format!("{}未配置；请设置 {env_name}", kind.product());
    json!({
        "phase": "unavailable",
        "status": copy::localized(&en, &zh),
        "badge": copy::localized("Not configured", "未配置"),
        "buttons": [],
        "notes": [],
    })
}

fn attach_failure(mut display: Value, result: Option<&ResultView>) -> Value {
    let Some(failure) =
        result.and_then(|result| (result.outcome == "failed").then_some(result.failure.as_ref()))
    else {
        return display;
    };
    let Some(failure) = failure else {
        return display;
    };
    if let Some(object) = display.get_mut("failure").and_then(Value::as_object_mut) {
        let details = match failure.exit_code {
            Some(code) => json!([failure.command, format!("exit {code}")]),
            None => json!([failure.command]),
        };
        object.insert("details".to_owned(), details);
    }
    display
}

fn start(operation: &str) -> Value {
    json!({ "kind": "start", "operation": operation })
}

fn button(label: Value, command: Value, variant: Option<&str>, confirm: Option<Value>) -> Value {
    let mut value = json!({ "label": label, "command": command });
    if let Some(variant) = variant {
        value["variant"] = json!(variant);
    }
    if let Some(confirm) = confirm {
        value["confirm"] = confirm;
    }
    value
}

fn confirm(text: &Phrases, title: &str, body: &str, label: &str) -> Value {
    json!({
        "title": text.text(title, &[]),
        "body": text.text(body, &[]),
        "label": text.text(label, &[]),
    })
}

fn failure_text(text: &Phrases, key: &str, result: Option<&ResultView>) -> Value {
    if result.is_some_and(|item| item.outcome == "failed") {
        json!({ "failure": { "text": text.text(key, &[]) } })
    } else {
        json!({})
    }
}

fn merge(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    base
}

fn present_feishu(
    account: &Account,
    operation: Option<&OperationView>,
    result: Option<&ResultView>,
) -> Value {
    let text = copy::feishu();
    let Account::Feishu {
        state,
        app_id,
        user_name,
    } = account
    else {
        return json!({ "phase": "checking", "status": text.text("status.checking", &[]), "buttons": [], "notes": [] });
    };
    if operation.is_some_and(|item| item.kind == "check") {
        return json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": [],
        });
    }
    if let Some(operation) = operation {
        return present_feishu_operation(operation, text);
    }
    let fail_key = if result.is_some_and(|item| item.kind == "link-app") {
        "failed.linkApp"
    } else {
        "failed"
    };
    let failure = failure_text(text, fail_key, result);
    match state {
        FeishuState::Unchecked => json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": [],
        }),
        FeishuState::Unconfigured => merge(
            json!({
                "phase": "disconnected",
                "status": text.text("status.disconnected", &[]),
                "badge": text.text("badge.disconnected", &[]),
                "buttons": [button(text.text("action.linkApp", &[]), start("link-app"), Some("primary"), None)],
                "connect": start("link-app"),
                "detail": text.text("detail.no-app", &[]),
                "notes": [],
            }),
            failure,
        ),
        FeishuState::SignedOut => merge(
            json!({
                "phase": "disconnected",
                "status": text.text("status.disconnected", &[]),
                "badge": text.text("badge.disconnected", &[]),
                "buttons": [button(text.text("action.signIn", &[]), start("sign-in"), Some("primary"), None)],
                "connect": start("sign-in"),
                "detail": text.text("detail.signed-out", &[]),
                "notes": app_notes(text, app_id),
            }),
            failure,
        ),
        FeishuState::Unverified => merge(
            json!({
                "phase": "unavailable",
                "status": text.text("status.unavailable", &[]),
                "badge": text.text("badge.unavailable", &[]),
                "buttons": [button(text.text("action.retry", &[]), start("check"), None, None)],
                "detail": text.text("detail.unavailable", &[]),
                "notes": app_notes(text, app_id),
            }),
            failure,
        ),
        FeishuState::Connected => {
            let detail = match user_name {
                Some(name) => text.text("detail.connectedAs", &[("name", name)]),
                None => text.text("detail.connected", &[]),
            };
            merge(
                json!({
                    "phase": "connected",
                    "status": text.text("status.connected", &[]),
                    "badge": text.text("badge.connected", &[]),
                    "buttons": [button(
                        text.text("action.signOut", &[]),
                        start("sign-out"),
                        None,
                        Some(confirm(text, "signOut.title", "signOut.body", "action.signOut")),
                    )],
                    "detail": detail,
                    "notes": app_notes(text, app_id),
                }),
                failure,
            )
        }
    }
}

fn present_feishu_operation(operation: &OperationView, text: &Phrases) -> Value {
    let step = if operation.kind == "sign-out" {
        "step.signing-out"
    } else {
        match operation.phase.as_str() {
            "configuring" => "step.configuring",
            "authorizing" => "step.authorizing",
            _ => "step.connecting",
        }
    };
    let mut buttons = Vec::new();
    if operation.authorization_url.is_some() {
        buttons.push(button(
            text.text("action.open", &[]),
            json!({ "kind": "open" }),
            Some("primary"),
            None,
        ));
    }
    if operation.cancellable {
        buttons.push(button(
            text.text("action.cancel", &[]),
            json!({ "kind": "cancel" }),
            Some("ghost"),
            None,
        ));
    }
    let mut value = json!({
        "phase": "connecting",
        "status": text.text(step, &[]),
        "badge": text.text("badge.connecting", &[]),
        "buttons": buttons,
        "notes": [],
    });
    if operation.authorization_url.is_some() {
        let detail = match step {
            "step.configuring" => Some(text.text("detail.configuring", &[])),
            "step.authorizing" => Some(text.text("detail.authorizing", &[])),
            _ => None,
        };
        if let Some(detail) = detail {
            value["detail"] = detail;
        }
    }
    value
}

fn app_notes(text: &Phrases, app_id: &Option<String>) -> Vec<Value> {
    let Some(app_id) = app_id else {
        return Vec::new();
    };
    vec![json!({
        "text": text.text("app.linked", &[("id", app_id)]),
        "button": button(
            text.text("action.replaceApp", &[]),
            start("link-app"),
            Some("ghost"),
            Some(confirm(text, "replaceApp.title", "replaceApp.body", "action.replaceApp")),
        ),
    })]
}

fn present_dingtalk(
    account: &Account,
    operation: Option<&OperationView>,
    result: Option<&ResultView>,
) -> Value {
    let text = copy::dingtalk();
    let Account::Dingtalk {
        state,
        user_name,
        corp_name,
        ..
    } = account
    else {
        return json!({ "phase": "checking", "status": text.text("status.checking", &[]), "buttons": [], "notes": [] });
    };
    if let Some(operation) = operation.filter(|item| item.kind == "check") {
        let status = if operation.phase == "downloading" {
            text.text("step.downloading", &[])
        } else {
            text.text("status.checking", &[])
        };
        let buttons = if operation.cancellable {
            vec![cancel_button(text)]
        } else {
            Vec::new()
        };
        return json!({
            "phase": "checking",
            "status": status,
            "buttons": buttons,
            "notes": [],
        });
    }
    if let Some(operation) = operation {
        return present_sign_operation(operation, text);
    }
    let fail_key = if result.is_some_and(|item| item.kind == "sign-in") {
        "failed.signIn"
    } else {
        "failed"
    };
    let failure = failure_text(text, fail_key, result);
    let failed = result.is_some_and(|item| item.outcome == "failed");
    let unavailable = |missing: bool| {
        merge(
            json!({
                "phase": "unavailable",
                "status": text.text("status.unavailable", &[]),
                "badge": text.text("badge.unavailable", &[]),
                "buttons": [button(text.text("action.retry", &[]), start("check"), None, None)],
                "detail": text.text(if missing { "detail.missing" } else { "detail.unavailable" }, &[]),
                "notes": [],
            }),
            failure.clone(),
        )
    };
    match state {
        DingtalkState::Unchecked if !failed => json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": [],
        }),
        DingtalkState::Unchecked => unavailable(false),
        DingtalkState::NotInstalled => unavailable(true),
        DingtalkState::Unverified => unavailable(false),
        DingtalkState::SignedOut => merge(
            json!({
                "phase": "disconnected",
                "status": text.text("status.disconnected", &[]),
                "badge": text.text("badge.disconnected", &[]),
                "buttons": [button(text.text("action.connect", &[]), start("sign-in"), Some("primary"), None)],
                "connect": start("sign-in"),
                "detail": text.text("detail.disconnected", &[]),
                "notes": [],
            }),
            failure,
        ),
        DingtalkState::Connected => {
            let detail = match (user_name, corp_name) {
                (Some(name), Some(org)) => {
                    text.text("detail.connectedIn", &[("name", name), ("org", org)])
                }
                (Some(name), None) => text.text("detail.connectedAs", &[("name", name)]),
                _ => text.text("detail.connected", &[]),
            };
            merge(
                json!({
                    "phase": "connected",
                    "status": text.text("status.connected", &[]),
                    "badge": text.text("badge.connected", &[]),
                    "buttons": [
                        button(text.text("action.addAccount", &[]), start("sign-in"), None, None),
                        button(
                            text.text("action.signOut", &[]),
                            start("sign-out"),
                            None,
                            Some(confirm(text, "signOut.title", "signOut.body", "action.signOut")),
                        ),
                    ],
                    "detail": detail,
                    "notes": [],
                }),
                failure,
            )
        }
    }
}

fn present_sign_operation(operation: &OperationView, text: &Phrases) -> Value {
    let step = if operation.kind == "sign-out" {
        "step.signing-out"
    } else if operation.phase == "authorizing" {
        "step.authorizing"
    } else {
        "step.connecting"
    };
    let authorizing = step == "step.authorizing" && operation.authorization_url.is_some();
    let mut buttons = Vec::new();
    if authorizing {
        buttons.push(button(
            text.text("action.open", &[]),
            json!({ "kind": "open" }),
            Some("primary"),
            None,
        ));
    }
    if operation.cancellable {
        buttons.push(cancel_button(text));
    }
    let mut value = json!({
        "phase": "connecting",
        "status": text.text(step, &[]),
        "badge": text.text("badge.connecting", &[]),
        "buttons": buttons,
        "notes": [],
    });
    if authorizing {
        value["detail"] = text.text("detail.authorizing", &[]);
    }
    value
}

fn cancel_button(text: &Phrases) -> Value {
    button(
        text.text("action.cancel", &[]),
        json!({ "kind": "cancel" }),
        Some("ghost"),
        None,
    )
}

fn skill_notes(text: &Phrases, skills: SkillsState) -> Vec<Value> {
    match skills {
        SkillsState::Installed => Vec::new(),
        SkillsState::Downloading => vec![json!({ "text": text.text("skills.downloading", &[]) })],
        SkillsState::Failed => vec![json!({
            "text": text.text("skills.failed", &[]),
            "button": button(text.text("action.retry", &[]), start("check"), None, None),
        })],
    }
}

fn present_wecom(
    account: &Account,
    operation: Option<&OperationView>,
    result: Option<&ResultView>,
) -> Value {
    let text = copy::wecom();
    let Account::Wecom {
        state,
        bot_id,
        skills,
    } = account
    else {
        return json!({ "phase": "checking", "status": text.text("status.checking", &[]), "buttons": [], "notes": [] });
    };
    let notes = skill_notes(text, *skills);
    if operation.is_some_and(|item| item.kind == "check") {
        return json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": notes,
        });
    }
    if let Some(operation) = operation {
        let step = if operation.phase == "authorizing" {
            "step.authorizing"
        } else {
            "step.connecting"
        };
        let mut buttons = Vec::new();
        if operation.authorization_url.is_some() {
            buttons.push(button(
                text.text("action.open", &[]),
                json!({ "kind": "open" }),
                Some("primary"),
                None,
            ));
        }
        if operation.cancellable {
            buttons.push(cancel_button(text));
        }
        let mut value = json!({
            "phase": "connecting",
            "status": text.text(step, &[]),
            "badge": text.text("badge.connecting", &[]),
            "buttons": buttons,
            "notes": notes,
        });
        if operation.authorization_url.is_some() {
            value["detail"] = text.text("detail.authorizing", &[]);
        }
        return value;
    }
    let failure = failure_text(text, "failed", result);
    let failed = result.is_some_and(|item| item.outcome == "failed");
    match state {
        WecomState::Unchecked if !failed => json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": notes,
        }),
        WecomState::Unchecked => merge(
            json!({
                "phase": "unavailable",
                "status": text.text("status.unavailable", &[]),
                "badge": text.text("badge.unavailable", &[]),
                "buttons": [button(text.text("action.retry", &[]), start("check"), None, None)],
                "detail": text.text("detail.unavailable", &[]),
                "notes": notes,
            }),
            failure,
        ),
        WecomState::Unauthorized => merge(
            json!({
                "phase": "disconnected",
                "status": text.text("status.disconnected", &[]),
                "badge": text.text("badge.disconnected", &[]),
                "buttons": [button(text.text("action.connect", &[]), start("connect"), Some("primary"), None)],
                "connect": start("connect"),
                "detail": text.text("detail.disconnected", &[]),
                "notes": notes,
            }),
            failure,
        ),
        WecomState::Authorized => {
            let mut notes = notes;
            if let Some(bot_id) = bot_id {
                notes.insert(
                    0,
                    json!({ "text": text.text("bot.bound", &[("id", bot_id)]) }),
                );
            }
            merge(
                json!({
                    "phase": "connected",
                    "status": text.text("status.connected", &[]),
                    "badge": text.text("badge.connected", &[]),
                    "buttons": [button(
                        text.text("action.rebind", &[]),
                        start("connect"),
                        None,
                        Some(confirm(text, "rebind.title", "rebind.body", "action.rebind")),
                    )],
                    "detail": text.text("detail.connected", &[]),
                    "notes": notes,
                }),
                failure,
            )
        }
    }
}

fn present_meeting(
    account: &Account,
    operation: Option<&OperationView>,
    result: Option<&ResultView>,
) -> Value {
    let text = copy::tencent_meeting();
    let Account::Meeting {
        state,
        user_name,
        skills,
    } = account
    else {
        return json!({ "phase": "checking", "status": text.text("status.checking", &[]), "buttons": [], "notes": [] });
    };
    let notes = skill_notes(text, *skills);
    if operation.is_some_and(|item| item.kind == "check") {
        return json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": notes,
        });
    }
    if let Some(operation) = operation {
        let mut value = present_sign_operation(operation, text);
        value["notes"] = json!(notes);
        return value;
    }
    let failure = failure_text(text, "failed", result);
    let failed = result.is_some_and(|item| item.outcome == "failed");
    let unavailable = merge(
        json!({
            "phase": "unavailable",
            "status": text.text("status.unavailable", &[]),
            "badge": text.text("badge.unavailable", &[]),
            "buttons": [button(text.text("action.retry", &[]), start("check"), None, None)],
            "detail": text.text("detail.unavailable", &[]),
            "notes": notes,
        }),
        failure.clone(),
    );
    match state {
        MeetingState::Unchecked if !failed => json!({
            "phase": "checking",
            "status": text.text("status.checking", &[]),
            "buttons": [],
            "notes": notes,
        }),
        MeetingState::Unchecked | MeetingState::Unverified => unavailable,
        MeetingState::SignedOut => merge(
            json!({
                "phase": "disconnected",
                "status": text.text("status.disconnected", &[]),
                "badge": text.text("badge.disconnected", &[]),
                "buttons": [button(text.text("action.connect", &[]), start("sign-in"), Some("primary"), None)],
                "connect": start("sign-in"),
                "detail": text.text("detail.disconnected", &[]),
                "notes": notes,
            }),
            failure,
        ),
        MeetingState::Connected => merge(
            json!({
                "phase": "connected",
                "status": text.text("status.connected", &[]),
                "badge": text.text("badge.connected", &[]),
                "buttons": [button(
                    text.text("action.signOut", &[]),
                    start("sign-out"),
                    None,
                    Some(confirm(text, "signOut.title", "signOut.body", "action.signOut")),
                )],
                "detail": text.text("detail.connected", &[("name", user_name.as_deref().unwrap_or(""))]),
                "notes": notes,
            }),
            failure,
        ),
    }
}

fn present_mcp(
    phrases: &McpPhrases,
    account: &Account,
    operation: Option<&OperationView>,
    result: Option<&ResultView>,
) -> Value {
    let shared = copy::mcp_shared();
    let state = match account {
        Account::Mcp { state } => state,
        _ => {
            return json!({
                "phase": "checking",
                "status": shared.text("status.checking", &[]),
                "buttons": [],
                "notes": [],
            });
        }
    };
    if let Some(operation) = operation.filter(|item| item.kind == "connect") {
        let mut buttons = Vec::new();
        if operation.authorization_url.is_some() {
            buttons.push(button(
                shared.text("action.open", &[]),
                json!({ "kind": "open" }),
                Some("primary"),
                None,
            ));
        }
        if operation.cancellable {
            buttons.push(button(
                shared.text("action.cancel", &[]),
                json!({ "kind": "cancel" }),
                Some("ghost"),
                None,
            ));
        }
        let (status_key, detail) = if operation.authorization_url.is_some() {
            (
                "status.waiting-browser",
                phrases.text(&["detail", "waitingBrowser"]),
            )
        } else {
            (
                "status.authorizing",
                phrases.text(&["detail", "authorizing"]),
            )
        };
        return json!({
            "phase": "connecting",
            "status": shared.text(status_key, &[]),
            "badge": shared.text("badge.connecting", &[]),
            "detail": detail,
            "buttons": buttons,
            "notes": [],
        });
    }
    if operation.is_some_and(|item| item.kind == "retry") {
        return json!({
            "phase": "connecting",
            "status": shared.text("status.connecting", &[]),
            "badge": shared.text("badge.connecting", &[]),
            "detail": phrases.text(&["detail", "connecting"]),
            "buttons": [],
            "notes": [],
        });
    }
    let failure = if result.is_some_and(|item| item.outcome == "failed") {
        json!({ "failure": { "text": shared.text("failed", &[]) } })
    } else {
        json!({})
    };
    match state {
        McpLinkState::Connected { .. } => {
            let sign_out = shared.text("action.signOut", &[]);
            json!({
                "phase": "connected",
                "status": shared.text("status.connected", &[]),
                "badge": shared.text("badge.connected", &[]),
                "detail": phrases.text(&["detail", "connected"]),
                "notes": [],
                "buttons": [
                    button(shared.text("action.reauthorize", &[]), start("connect"), None, None),
                    button(
                        sign_out.clone(),
                        start("sign-out"),
                        None,
                        Some(json!({
                            "title": phrases.text(&["signOut", "title"]),
                            "body": phrases.text(&["signOut", "body"]),
                            "label": sign_out,
                        })),
                    ),
                ],
            })
        }
        McpLinkState::Connecting => json!({
            "phase": "connecting",
            "status": shared.text("status.connecting", &[]),
            "badge": shared.text("badge.connecting", &[]),
            "detail": phrases.text(&["detail", "connecting"]),
            "buttons": [],
            "notes": [],
        }),
        McpLinkState::WaitingAuthorization {
            reason: McpAuthReason::Missing,
        } => merge(
            json!({
                "phase": "disconnected",
                "status": shared.text("status.disconnected", &[]),
                "badge": shared.text("badge.disconnected", &[]),
                "detail": phrases.text(&["detail", "disconnected"]),
                "buttons": [button(phrases.text(&["connect"]), start("connect"), Some("primary"), None)],
                "connect": start("connect"),
                "notes": [],
            }),
            failure,
        ),
        McpLinkState::WaitingAuthorization { reason } => merge(
            json!({
                "phase": "disconnected",
                "status": shared.text("status.reconnect", &[]),
                "badge": shared.text("badge.reconnect", &[]),
                "detail": reconnect_detail(phrases, *reason),
                "buttons": [button(shared.text("action.reconnect", &[]), start("connect"), Some("primary"), None)],
                "connect": start("connect"),
                "notes": [],
            }),
            failure,
        ),
        McpLinkState::Closed => mcp_unavailable(true, &failure),
        McpLinkState::Failed { retryable, .. } => mcp_unavailable(*retryable, &failure),
        McpLinkState::Disabled | McpLinkState::WaitingCredentials => {
            mcp_unavailable(false, &failure)
        }
    }
}

fn reconnect_detail(phrases: &McpPhrases, reason: McpAuthReason) -> Value {
    let shared = copy::mcp_shared();
    match reason {
        McpAuthReason::Rejected => phrases.text(&["detail", "rejected"]),
        McpAuthReason::Scope => phrases.text(&["detail", "scope"]),
        McpAuthReason::Expired => shared.text("detail.reconnect.expired", &[]),
        McpAuthReason::Binding => shared.text("detail.reconnect.binding", &[]),
        McpAuthReason::Missing => phrases.text(&["detail", "disconnected"]),
    }
}

fn mcp_unavailable(retryable: bool, failure: &Value) -> Value {
    let shared = copy::mcp_shared();
    let buttons = if retryable {
        vec![button(
            shared.text("action.retry", &[]),
            start("retry"),
            None,
            None,
        )]
    } else {
        Vec::new()
    };
    merge(
        json!({
            "phase": "unavailable",
            "status": shared.text("status.unavailable", &[]),
            "badge": shared.text("badge.unavailable", &[]),
            "detail": shared.text("detail.unavailable", &[]),
            "buttons": buttons,
            "notes": [],
        }),
        failure.clone(),
    )
}
