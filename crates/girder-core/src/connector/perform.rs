//! Account operations each CLI connector runs.
//!
//! Upstream `account.ts` in `feishu`, `dingtalk`, `wecom`, and `tencent-meeting`. A failed
//! operation reports only the last command and its exit code. Command output is parsed here and
//! then dropped; it is not returned to the page.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::command::{self, CommandOutput};
use super::present::{
    Account, DingtalkState, FailureView, FeishuState, Kind, MeetingState, WecomState,
};
use super::upstream::SkillsState;

/// What a check may do about upstream guides.
pub trait Guides: Send {
    /// Current download state.
    fn state(&self) -> SkillsState;
    /// Start a download when the state is `failed`. Returns the state after the attempt.
    fn retry(&mut self) -> SkillsState;
}

/// What a DingTalk check may do about the pinned `dws` release.
pub trait Release: Send {
    /// Whether `dws` is already executable.
    fn installed(&self) -> bool;
    /// Download and verify the pinned release.
    ///
    /// # Errors
    ///
    /// The download or the pin check failed. The message must not include archive bytes.
    fn install(&mut self) -> Result<(), String>;
}

/// No guides to download.
#[derive(Clone, Copy)]
pub struct StaticGuides(pub SkillsState);

impl Guides for StaticGuides {
    fn state(&self) -> SkillsState {
        self.0
    }

    fn retry(&mut self) -> SkillsState {
        self.0
    }
}

/// A release that is already on disk.
#[derive(Clone, Copy)]
pub struct InstalledRelease;

impl Release for InstalledRelease {
    fn installed(&self) -> bool {
        true
    }

    fn install(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// The account, the operation in progress, and the last result.
#[derive(Debug)]
pub struct Session {
    /// Credential-free account.
    pub account: Account,
    /// Running operation.
    pub live: Option<Live>,
    /// Last finished operation.
    pub result: Option<super::present::ResultView>,
}

/// One running operation.
#[derive(Debug)]
pub struct Live {
    /// Operation id.
    pub id: String,
    /// Page operation.
    pub kind: String,
    /// Current phase.
    pub phase: String,
    /// Phases the page may cancel.
    pub cancellable_phases: &'static [&'static str],
    /// Accepted authorization URL.
    pub authorization_url: Option<String>,
    /// Last command, updated as commands run.
    pub failure: Option<FailureView>,
    /// Cancels the operation and the process it owns.
    pub cancel: CancellationToken,
}

impl Live {
    /// Whether the current phase accepts cancel.
    #[must_use]
    pub fn can_cancel(&self) -> bool {
        self.cancellable_phases.contains(&self.phase.as_str())
    }

    /// The view the presenter reads.
    #[must_use]
    pub fn view(&self) -> super::present::OperationView {
        super::present::OperationView {
            id: self.id.clone(),
            kind: self.kind.clone(),
            phase: self.phase.clone(),
            cancellable: self.can_cancel(),
            authorization_url: self.authorization_url.clone(),
        }
    }
}

/// Phase changes, link offers, and command runs for one operation.
pub struct Control {
    executable: PathBuf,
    hosts: &'static [&'static str],
    /// Shared with [`Live::cancel`].
    pub cancel: CancellationToken,
    session: Arc<Mutex<Session>>,
    wake: watch::Sender<u64>,
}

impl Control {
    /// Builds a control for one operation.
    #[must_use]
    pub fn new(
        executable: PathBuf,
        hosts: &'static [&'static str],
        cancel: CancellationToken,
        session: Arc<Mutex<Session>>,
        wake: watch::Sender<u64>,
    ) -> Self {
        Self {
            executable,
            hosts,
            cancel,
            session,
            wake,
        }
    }

    fn touch(&self) {
        self.wake.send_modify(|value| *value = value.wrapping_add(1));
    }

    /// Enters `phase` and clears the current authorization link.
    ///
    /// # Errors
    ///
    /// The operation was cancelled.
    pub fn stage(&self, phase: &str) -> Result<(), ()> {
        if self.cancel.is_cancelled() {
            return Err(());
        }
        {
            let mut session = lock(&self.session);
            let Some(live) = session.live.as_mut() else {
                return Err(());
            };
            live.phase = phase.to_owned();
            live.authorization_url = None;
        }
        self.touch();
        Ok(())
    }

    /// Offers an authorization link. An untrusted link is ignored.
    pub fn offer(&self, url: &str) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        let Some(href) = command::accept_authorization_url(url, self.hosts) else {
            return false;
        };
        {
            let mut session = lock(&self.session);
            let Some(live) = session.live.as_mut() else {
                return false;
            };
            live.authorization_url = Some(href);
        }
        self.touch();
        true
    }

    /// Replaces the account and notifies watchers.
    pub fn publish(&self, account: Account) {
        lock(&self.session).account = account;
        self.touch();
    }

    fn snapshot(&self) -> Account {
        lock(&self.session).account.clone()
    }

    /// Runs one command of this CLI.
    ///
    /// # Errors
    ///
    /// The command could not be spawned, timed out, was cancelled, or overflowed stdout.
    /// A nonzero exit is still `Ok`; the caller decides what it means.
    pub fn run(
        &self,
        command: &str,
        args: &[&str],
        awaits_user: bool,
        on_line: Option<&mut dyn FnMut(&str, &str)>,
    ) -> Result<CommandOutput, ()> {
        {
            let mut session = lock(&self.session);
            if let Some(live) = session.live.as_mut() {
                live.failure = Some(FailureView {
                    command: command.to_owned(),
                    exit_code: None,
                });
            }
        }
        if self.cancel.is_cancelled() {
            return Err(());
        }
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let timeout = if awaits_user {
            command::AUTHORIZATION_TIMEOUT
        } else {
            command::COMMAND_TIMEOUT
        };
        let result = command::run_command(
            &self.executable,
            &owned,
            timeout,
            &self.cancel,
            on_line,
        );
        match result {
            Ok(output) => {
                let mut session = lock(&self.session);
                if let Some(live) = session.live.as_mut()
                    && let Some(failure) = live.failure.as_mut()
                {
                    failure.exit_code = output.exit_code;
                }
                Ok(output)
            }
            Err(_) => Err(()),
        }
    }
}

fn lock(session: &Mutex<Session>) -> std::sync::MutexGuard<'_, Session> {
    session.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Carries out one page operation.
///
/// # Errors
///
/// The command failed, its output was not the expected shape, or the account it left is not the
/// one the operation set out to reach. Cancellation is also an error; the caller distinguishes it
/// by the cancellation token.
pub fn perform(
    kind: Kind,
    operation: &str,
    control: &Control,
    guides: &mut dyn Guides,
    release: &mut dyn Release,
) -> Result<(), ()> {
    match kind {
        Kind::Feishu => feishu(operation, control),
        Kind::Dingtalk => dingtalk(operation, control, release),
        Kind::Wecom => wecom(operation, control, guides),
        Kind::Meeting => meeting(operation, control, guides),
        Kind::Linear | Kind::Notion | Kind::Docs => Ok(()),
    }
}

fn feishu(operation: &str, control: &Control) -> Result<(), ()> {
    match operation {
        "check" => {
            let _ = feishu_check(control)?;
            Ok(())
        }
        "link-app" => feishu_link(control),
        "sign-in" => feishu_sign_in(control),
        "sign-out" => {
            control.stage("signing-out")?;
            let result = control.run("auth-logout", &["auth", "logout", "--json"], false, None)?;
            if result.exit_code != Some(0) {
                return Err(());
            }
            let _ = feishu_check(control)?;
            Ok(())
        }
        _ => Err(()),
    }
}

fn feishu_link(control: &Control) -> Result<(), ()> {
    control.stage("configuring")?;
    let mut offered = false;
    let setup = control.run(
        "config-init",
        &["config", "init", "--new"],
        true,
        Some(&mut |stream, line| {
            if stream == "stderr" && !offered {
                if let Some(link) = https_line(line) {
                    offered = control.offer(link);
                }
            }
        }),
    )?;
    if setup.exit_code != Some(0) {
        return Err(());
    }
    control.stage("checking")?;
    let checked = feishu_check(control)?;
    if checked.state == FeishuState::Unconfigured {
        return Err(());
    }
    Ok(())
}

struct FeishuChecked {
    state: FeishuState,
    open_id: Option<String>,
}

fn feishu_sign_in(control: &Control) -> Result<(), ()> {
    control.stage("authorizing")?;
    let mut complete: Option<(String, Vec<String>)> = None;
    let login = control.run(
        "auth-login",
        &["auth", "login", "--json"],
        true,
        Some(&mut |stream, line| {
            if stream != "stdout" || !line.starts_with('{') {
                return;
            }
            let Some(value) = parse_json(line) else {
                return;
            };
            if value.get("event").and_then(Value::as_str) == Some("device_authorization") {
                if let Some(url) = value.get("verification_uri_complete").and_then(Value::as_str) {
                    let _ = control.offer(url);
                }
            }
            if value.get("event").and_then(Value::as_str) == Some("authorization_complete") {
                let open_id = value
                    .get("user_open_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                let missing = value
                    .get("missing")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
                if let (Some(open_id), Some(missing)) = (open_id, missing) {
                    complete = Some((open_id, missing));
                }
            }
        }),
    )?;
    let Some((open_id, missing)) = complete else {
        return Err(());
    };
    let exit = login.exit_code;
    let partial = exit == Some(3) && !missing.is_empty();
    if exit != Some(0) && !partial {
        return Err(());
    }
    control.stage("verifying")?;
    let checked = feishu_check(control)?;
    if checked.state != FeishuState::Connected || checked.open_id.as_deref() != Some(open_id.as_str())
    {
        return Err(());
    }
    Ok(())
}

fn feishu_check(control: &Control) -> Result<FeishuChecked, ()> {
    let args = ["auth", "status", "--verify", "--json"];
    let result = control.run("auth-status", &args, false, None)?;
    if result.exit_code != Some(0) {
        if !feishu_not_configured(&result.stderr) {
            return Err(());
        }
        control.publish(Account::Feishu {
            state: FeishuState::Unconfigured,
            app_id: None,
            user_name: None,
        });
        return Ok(FeishuChecked {
            state: FeishuState::Unconfigured,
            open_id: None,
        });
    }
    let Some(status) = parse_json(&result.stdout) else {
        return Err(());
    };
    let Some(app_id) = status
        .get("appId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return Err(());
    };
    let Some(user) = status.pointer("/identities/user") else {
        return Err(());
    };
    let Some(user_status) = user.get("status").and_then(Value::as_str) else {
        return Err(());
    };
    let available = user.get("available").and_then(Value::as_bool).unwrap_or(false);
    let verified = user.get("verified").and_then(Value::as_bool);
    let user_name = user
        .get("userName")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let open_id = user
        .get("openId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let state = if available && verified == Some(true) {
        FeishuState::Connected
    } else if matches!(user_status, "missing" | "not_configured" | "needs_refresh") {
        FeishuState::SignedOut
    } else {
        FeishuState::Unverified
    };
    control.publish(Account::Feishu {
        state,
        app_id: Some(app_id),
        user_name: if state == FeishuState::Connected {
            user_name
        } else {
            None
        },
    });
    Ok(FeishuChecked { state, open_id })
}

fn feishu_not_configured(stderr: &str) -> bool {
    let Some(value) = parse_json(stderr.trim()) else {
        return false;
    };
    value.get("ok").and_then(Value::as_bool) == Some(false)
        && value.pointer("/error/subtype").and_then(Value::as_str) == Some("not_configured")
}

fn dingtalk(operation: &str, control: &Control, release: &mut dyn Release) -> Result<(), ()> {
    match operation {
        "check" => {
            let _ = dingtalk_check(control, release)?;
            Ok(())
        }
        "sign-in" => {
            control.stage("authorizing")?;
            let login = control.run(
                "auth-login",
                &["auth", "login", "--no-browser", "--format", "json"],
                true,
                Some(&mut |stream, line| {
                    if stream == "stderr" {
                        if let Some(link) = https_line(line) {
                            let _ = control.offer(link);
                        }
                    }
                }),
            )?;
            if login.exit_code != Some(0) {
                return Err(());
            }
            control.stage("checking")?;
            if !dingtalk_connected(&dingtalk_check(control, release)?) {
                return Err(());
            }
            Ok(())
        }
        "sign-out" => {
            let profile = match control.snapshot() {
                Account::Dingtalk { profile, .. } => profile,
                _ => None,
            };
            let Some(profile) = profile else {
                return Err(());
            };
            control.stage("signing-out")?;
            let logout = control.run(
                "auth-logout",
                &["auth", "logout", "--profile", &profile],
                false,
                None,
            )?;
            if logout.exit_code != Some(0) {
                return Err(());
            }
            let _ = dingtalk_check(control, release)?;
            Ok(())
        }
        _ => Err(()),
    }
}

fn dingtalk_check(control: &Control, release: &mut dyn Release) -> Result<Account, ()> {
    if !release.installed() {
        control.stage("downloading")?;
        if release.install().is_err() {
            let account = Account::Dingtalk {
                state: DingtalkState::NotInstalled,
                user_name: None,
                corp_name: None,
                profile: None,
            };
            control.publish(account.clone());
            return Err(());
        }
        control.stage("checking")?;
    }
    let result = control.run(
        "auth-status",
        &["auth", "status", "--format", "json"],
        false,
        None,
    )?;
    let status = (result.exit_code == Some(0))
        .then(|| parse_json(&result.stdout))
        .flatten();
    let Some(status) = status else {
        return Err(());
    };
    let Some(authenticated) = status.get("authenticated").and_then(Value::as_bool) else {
        return Err(());
    };
    let reason = status.get("reason").and_then(Value::as_str).unwrap_or("");
    let inconclusive = matches!(
        reason,
        "local_state_requires_repair"
            | "local_state_unreadable"
            | "ciphertext_key_mismatch"
            | "dek_missing"
            | "keychain_unavailable"
    );
    let (state, user_name, corp_name, profile) = if !authenticated {
        let state = if inconclusive {
            DingtalkState::Unverified
        } else {
            DingtalkState::SignedOut
        };
        (state, None, None, None)
    } else {
        let user_name = status
            .get("user_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let corp_name = status
            .get("corp_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let profile = match (
            status.get("corp_id").and_then(Value::as_str),
            status.get("user_id").and_then(Value::as_str),
        ) {
            (Some(corp), Some(user)) if !corp.is_empty() && !user.is_empty() => {
                Some(format!("{corp}:{user}"))
            }
            _ => None,
        };
        (DingtalkState::Connected, user_name, corp_name, profile)
    };
    let account = Account::Dingtalk {
        state,
        user_name,
        corp_name,
        profile,
    };
    control.publish(account.clone());
    Ok(account)
}

fn wecom(operation: &str, control: &Control, guides: &mut dyn Guides) -> Result<(), ()> {
    match operation {
        "check" => {
            let _ = wecom_check(control, guides)?;
            Ok(())
        }
        "connect" => {
            control.stage("authorizing")?;
            let init = control.run(
                "auth-init",
                &["auth", "init", "--noninteractive", "--no-browser"],
                true,
                Some(&mut |stream, line| {
                    if stream == "stdout" {
                        if let Some(link) = https_line(line) {
                            let _ = control.offer(link);
                        }
                    }
                }),
            )?;
            if init.exit_code != Some(0) {
                return Err(());
            }
            control.stage("checking")?;
            if !wecom_authorized(&wecom_check(control, guides)?) {
                return Err(());
            }
            Ok(())
        }
        _ => Err(()),
    }
}

fn wecom_check(control: &Control, guides: &mut dyn Guides) -> Result<Account, ()> {
    let skills = if guides.state() == SkillsState::Installed {
        SkillsState::Installed
    } else {
        guides.retry()
    };
    let result = control.run("auth-status", &["auth", "show"], false, None)?;
    let Some((state, bot_id)) = (result.exit_code == Some(0))
        .then(|| wecom_status(&result.stdout))
        .flatten()
    else {
        return Err(());
    };
    let account = Account::Wecom {
        state,
        bot_id,
        skills,
    };
    control.publish(account.clone());
    Ok(account)
}

fn wecom_status(stdout: &str) -> Option<(WecomState, Option<String>)> {
    let mut state = None;
    let mut bot = None;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Status:") {
            match rest.trim() {
                "authorized" => state = Some(WecomState::Authorized),
                "unauthorized" => state = Some(WecomState::Unauthorized),
                _ => {}
            }
        }
        if let Some(rest) = line.strip_prefix("Bot ID:") {
            let id = rest.trim();
            if !id.is_empty() && !id.chars().any(char::is_whitespace) {
                bot = Some(id.to_owned());
            }
        }
    }
    let state = state?;
    let bot = (state == WecomState::Authorized).then_some(bot).flatten();
    Some((state, bot))
}

fn meeting(operation: &str, control: &Control, guides: &mut dyn Guides) -> Result<(), ()> {
    match operation {
        "check" => {
            let _ = meeting_check(control, guides)?;
            Ok(())
        }
        "sign-in" => {
            control.stage("authorizing")?;
            let login = control.run(
                "auth-login",
                &["auth", "login", "--no-browser"],
                true,
                Some(&mut |stream, line| {
                    if stream == "stdout" {
                        if let Some(link) = authorize_url_line(line) {
                            let _ = control.offer(link);
                        }
                    }
                }),
            )?;
            if login.exit_code != Some(0) {
                return Err(());
            }
            control.stage("checking")?;
            if !meeting_connected(&meeting_check(control, guides)?) {
                return Err(());
            }
            Ok(())
        }
        "sign-out" => {
            control.stage("signing-out")?;
            let logout = control.run("auth-logout", &["auth", "logout"], false, None)?;
            if logout.exit_code != Some(0) {
                return Err(());
            }
            let _ = meeting_check(control, guides)?;
            Ok(())
        }
        _ => Err(()),
    }
}

fn meeting_check(control: &Control, guides: &mut dyn Guides) -> Result<Account, ()> {
    let skills = if guides.state() == SkillsState::Installed {
        SkillsState::Installed
    } else {
        guides.retry()
    };
    let result = control.run("auth-status", &["auth", "status"], false, None)?;
    let Some((state, user_name)) = (result.exit_code == Some(0))
        .then(|| meeting_status(&result.stdout))
        .flatten()
    else {
        return Err(());
    };
    let account = Account::Meeting {
        state,
        user_name,
        skills,
    };
    control.publish(account.clone());
    Ok(account)
}

fn meeting_status(stdout: &str) -> Option<(MeetingState, Option<String>)> {
    for line in stdout.lines() {
        let line = line.trim();
        if line.starts_with("Not logged in") || line.starts_with("Session has expired") {
            return Some((MeetingState::SignedOut, None));
        }
    }
    let logged_in = stdout.lines().any(|line| line.trim() == "Logged in");
    if !logged_in {
        return None;
    }
    if stdout.lines().any(refresh_expired) {
        return Some((MeetingState::SignedOut, None));
    }
    let user_name = stdout.lines().find_map(user_name_line).map(str::to_owned);
    match user_name {
        Some(name) => Some((MeetingState::Connected, Some(name))),
        None => Some((MeetingState::Unverified, None)),
    }
}

fn refresh_expired(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix("RefreshToken:") else {
        return false;
    };
    let rest = rest.trim();
    rest == "expired" || rest.starts_with("expired ")
}

fn user_name_line(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("UserName:")?.trim();
    if rest.is_empty() { None } else { Some(rest) }
}

fn https_line(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.starts_with("https://") && !line.chars().any(char::is_whitespace) {
        Some(line)
    } else {
        None
    }
}

fn authorize_url_line(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("authorize url:")?.trim();
    https_line(rest)
}

fn dingtalk_connected(account: &Account) -> bool {
    matches!(
        account,
        Account::Dingtalk {
            state: DingtalkState::Connected,
            ..
        }
    )
}

fn wecom_authorized(account: &Account) -> bool {
    matches!(
        account,
        Account::Wecom {
            state: WecomState::Authorized,
            ..
        }
    )
}

fn meeting_connected(account: &Account) -> bool {
    matches!(
        account,
        Account::Meeting {
            state: MeetingState::Connected,
            ..
        }
    )
}

fn parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

