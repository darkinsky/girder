//! Authenticated Platform reads: profile, balance, notifications, and logout.
//!
//! The grant stays in the `x-dsh-auth-token` header. A response body is projected down to the
//! fields the account UI reads, so a token echoed by Platform never crosses the Remote reply.

use std::time::Duration;

use serde_json::{Value, json};

const TOKEN_HEADER: &str = "x-dsh-auth-token";

pub(super) type HeaderPairs = Vec<(String, String)>;

const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "x-dsh-auth-token",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "content-type",
];

/// Why an authenticated Platform call did not return business data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlatformError {
    /// HTTP 401 or response code 40003. The stored grant should be removed.
    Unauthorized,
    /// Transport, HTTP, or response-shape failure. The code is safe to show.
    Failed(&'static str),
}

/// Reads the token from a stored grant string. Tests cover the legacy shape; live reads use records.
#[cfg(test)]
pub(super) fn grant_token(raw: &str, origin: &str) -> Result<String, &'static str> {
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return if token_text(raw) {
            Ok(raw.to_owned())
        } else {
            Err("storage")
        };
    };
    if let Some(token) = parsed.as_str() {
        return if token_text(token) {
            Ok(token.to_owned())
        } else {
            Err("storage")
        };
    }
    let Some(object) = parsed.as_object() else {
        return Err("storage");
    };
    if object
        .get("version")
        .is_some_and(|version| version.as_u64() != Some(1))
    {
        return Err("storage");
    }
    if object
        .get("issuer")
        .and_then(Value::as_str)
        .is_some_and(|issuer| issuer != origin)
    {
        return Err("protocol");
    }
    object
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| token_text(token))
        .map(str::to_owned)
        .ok_or("storage")
}

/// Client identity headers over deployment headers. Identity wins; a bad version is refused.
pub(super) fn client_headers(
    args: &Value,
    index: &str,
    platform: &str,
    deployment: &HeaderPairs,
) -> Result<HeaderPairs, ()> {
    let client = args
        .get("client")
        .filter(|value| value.is_object())
        .or_else(|| args.get(index).filter(|value| value.is_object()))
        .unwrap_or(args);
    let version = client.get("version").and_then(Value::as_str).unwrap_or("");
    if !header_value(version) {
        return Err(());
    }
    let locale = client.get("locale").and_then(Value::as_str).unwrap_or("");
    let wire = if locale
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .eq_ignore_ascii_case("zh")
    {
        "zh_CN"
    } else {
        "en_US"
    };
    let offset = match client.get("timezoneOffsetSeconds") {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_i64().ok_or(())?,
    };
    let identity = [
        ("x-client-bundle-id", String::new()),
        ("x-client-platform", platform.to_owned()),
        ("x-client-version", version.to_owned()),
        ("x-client-locale", wire.to_owned()),
        ("x-client-timezone-offset", offset.to_string()),
    ];
    let mut headers = Vec::new();
    for (name, value) in deployment {
        if identity
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    headers.extend(identity.map(|(name, value)| (name.to_owned(), value)));
    Ok(headers)
}

/// Deployment headers from a JSON object. A reserved, duplicate, or invalid header drops the set.
#[must_use]
pub fn parse_deployment_headers(raw: &str) -> Option<HeaderPairs> {
    let Value::Object(map) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut headers = HeaderPairs::new();
    for (name, value) in map {
        let value = value.as_str()?;
        let key = name.to_ascii_lowercase();
        if !header_name(&name)
            || !header_value(value)
            || RESERVED_HEADERS.contains(&key.as_str())
            || !seen.insert(key)
        {
            return None;
        }
        headers.push((name, value.to_owned()));
    }
    Some(headers)
}

/// `desktop-win`, `desktop-mac`, or `web`.
#[must_use]
pub fn client_platform_name(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "win32" | "desktop-win" => "desktop-win",
        "darwin" | "macos" | "desktop-mac" => "desktop-mac",
        _ => "web",
    }
}

pub(super) fn merge_cookie(headers: &mut HeaderPairs, cookie: &str) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
    {
        *existing = merge_cookie_values(existing, cookie);
    } else {
        headers.push(("cookie".to_owned(), cookie.to_owned()));
    }
}

pub(super) async fn read_profile(
    origin: &str,
    token: &str,
    headers: &HeaderPairs,
    timeout: Duration,
) -> Result<Value, PlatformError> {
    let data = authed(
        origin,
        "GET",
        "/auth-api/v0/users/current",
        token,
        headers,
        None,
        timeout,
    )
    .await?;
    project_profile(&data).ok_or(PlatformError::Failed("protocol"))
}

/// Projects an `auth_exchange` user into the profile shape, or `None` when it does not parse.
///
/// An invalid optional user does not discard a token that already exchanged.
#[must_use]
pub(super) fn profile_from_user(value: &Value) -> Option<Value> {
    project_profile(value)
}

pub(super) async fn read_balance(
    origin: &str,
    token: &str,
    headers: &HeaderPairs,
    timeout: Duration,
) -> Result<Value, PlatformError> {
    let data = authed(
        origin,
        "GET",
        "/api/v0/users/get_user_summary",
        token,
        headers,
        None,
        timeout,
    )
    .await?;
    let normal = wallets(data.get("normal_wallets")).ok_or(PlatformError::Failed("protocol"))?;
    let bonus = wallets(data.get("bonus_wallets")).ok_or(PlatformError::Failed("protocol"))?;
    Ok(json!({ "status": "ready", "value": normal, "bonusWallets": bonus }))
}

pub(super) async fn read_notifications(
    origin: &str,
    token: &str,
    headers: &HeaderPairs,
    timeout: Duration,
) -> Result<Value, PlatformError> {
    let data = authed(
        origin,
        "GET",
        "/api/v0/users/notifications/list",
        token,
        headers,
        None,
        timeout,
    )
    .await?;
    let delay = data
        .get("next_poll_after")
        .and_then(poll_delay)
        .ok_or(PlatformError::Failed("protocol"))?;
    let notifications = data
        .get("notifications")
        .and_then(Value::as_array)
        .ok_or(PlatformError::Failed("protocol"))?
        .iter()
        .filter_map(project_notification)
        .collect::<Vec<_>>();
    let delay = if delay.fract() == 0.0 {
        json!(delay as i64)
    } else {
        json!(delay)
    };
    Ok(json!({ "nextPollAfterSeconds": delay, "notifications": notifications }))
}

pub(super) async fn read_notification_content(
    origin: &str,
    token: &str,
    id: &str,
    headers: &HeaderPairs,
    timeout: Duration,
) -> Result<Value, PlatformError> {
    if !notification_id(id) {
        return Err(PlatformError::Failed("protocol"));
    }
    let path = format!(
        "/api/v0/users/notifications/content?id={}",
        encode_component(id)
    );
    let data = authed(origin, "GET", &path, token, headers, None, timeout).await?;
    let projected = project_notification(&data).ok_or(PlatformError::Failed("protocol"))?;
    if projected.get("id").and_then(Value::as_str) != Some(id) {
        return Err(PlatformError::Failed("protocol"));
    }
    Ok(projected)
}

pub(super) async fn report_event(
    origin: &str,
    token: &str,
    id: &str,
    event: &str,
    headers: &HeaderPairs,
    timeout: Duration,
) -> Result<(), PlatformError> {
    if !notification_id(id) || !matches!(event, "displayed" | "cta_clicked" | "dismissed") {
        return Err(PlatformError::Failed("protocol"));
    }
    let data = authed(
        origin,
        "POST",
        "/api/v0/users/notifications/events",
        token,
        headers,
        Some(json!({ "notification_id": id, "type": event })),
        timeout,
    )
    .await?;
    if data.get("acked").and_then(Value::as_bool).is_none() {
        return Err(PlatformError::Failed("protocol"));
    }
    Ok(())
}

pub(super) async fn logout(
    origin: &str,
    token: &str,
    headers: &HeaderPairs,
    timeout: Duration,
) -> Result<(), PlatformError> {
    authed(
        origin,
        "POST",
        "/auth-api/v0/users/logout",
        token,
        headers,
        None,
        timeout,
    )
    .await?;
    Ok(())
}

/// Retries logout after the first attempt failed. Delay doubles on each later attempt.
pub(super) async fn revoke_again(
    origin: &str,
    token: &str,
    headers: &HeaderPairs,
    extra_retries: u32,
    delay: Duration,
    timeout: Duration,
) {
    for attempt in 0..extra_retries {
        tokio::time::sleep(delay.saturating_mul(1_u32 << attempt.min(5))).await;
        if logout(origin, token, headers, timeout).await.is_ok() {
            return;
        }
    }
}

async fn authed(
    origin: &str,
    method: &str,
    path: &str,
    token: &str,
    headers: &HeaderPairs,
    body: Option<Value>,
    timeout: Duration,
) -> Result<Value, PlatformError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| PlatformError::Failed("network"))?;
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| PlatformError::Failed("protocol"))?;
    let mut request = client
        .request(method, format!("{origin}{path}"))
        .header(TOKEN_HEADER, token);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if let Some(body) = body {
        request = request
            .header("content-type", "application/json")
            .json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|_| PlatformError::Failed("no-response"))?;
    if response.status().as_u16() == 401 {
        return Err(PlatformError::Unauthorized);
    }
    if !response.status().is_success() {
        return Err(PlatformError::Failed("network"));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| PlatformError::Failed("protocol"))?;
    if bytes.len() > 65_536 {
        return Err(PlatformError::Failed("protocol"));
    }
    let payload: Value =
        serde_json::from_slice(&bytes).map_err(|_| PlatformError::Failed("protocol"))?;
    if payload.get("code").and_then(Value::as_i64) == Some(40_003) {
        return Err(PlatformError::Unauthorized);
    }
    if payload.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(PlatformError::Failed("protocol"));
    }
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    if data.get("biz_code").and_then(Value::as_i64) != Some(0) {
        return Err(PlatformError::Failed("protocol"));
    }
    Ok(data.get("biz_data").cloned().unwrap_or(Value::Null))
}

fn project_profile(value: &Value) -> Option<Value> {
    let email = value.get("email").and_then(Value::as_str)?;
    let id = match value.get("id") {
        None | Some(Value::Null) => Value::Null,
        Some(id) => Value::String(id.as_str()?.to_owned()),
    };
    let identity = value.get("id_profile").filter(|item| !item.is_null());
    let name = identity
        .and_then(|item| item.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let picture = identity
        .and_then(|item| item.get("picture"))
        .and_then(Value::as_str)
        .filter(|picture| !picture.is_empty());
    let mobile = value
        .get("mobile")
        .and_then(Value::as_str)
        .filter(|item| !item.is_empty());
    let mobile_number = value
        .get("mobile_number")
        .and_then(Value::as_str)
        .filter(|item| !item.is_empty());
    let contact = mobile
        .or(mobile_number)
        .or(Some(email).filter(|item| !item.is_empty()));
    if identity.is_some() && identity.is_some_and(|item| !item.is_object()) {
        return None;
    }
    Some(json!({
        "status": "ready",
        "value": {
            "id": id,
            "name": name,
            "contact": contact,
            "avatarUrl": picture,
        }
    }))
}

fn wallets(value: Option<&Value>) -> Option<Vec<Value>> {
    let items = value?.as_array()?;
    let mut wallets = Vec::with_capacity(items.len());
    for item in items {
        let currency = item.get("currency").and_then(Value::as_str)?;
        if currency != "CNY" && currency != "USD" {
            return None;
        }
        let balance = item.get("balance").and_then(Value::as_str)?;
        if !decimal(balance) {
            return None;
        }
        wallets.push(json!({ "currency": currency, "balance": balance }));
    }
    Some(wallets)
}

fn project_notification(value: &Value) -> Option<Value> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| notification_id(id))?;
    let created = value
        .get("created_at")
        .and_then(Value::as_str)
        .filter(|text| iso_datetime(text))?;
    let display = match value.get("display_until") {
        None => return None,
        Some(Value::Null) => Value::Null,
        Some(text) => Value::String(text.as_str().filter(|text| iso_datetime(text))?.to_owned()),
    };
    let title = value.get("title").and_then(Value::as_str)?;
    let body = value.get("body").and_then(Value::as_str)?;
    let mut actions = Vec::new();
    for action in value.get("actions").and_then(Value::as_array)? {
        let label = action.get("label").and_then(Value::as_str)?;
        let style = action.get("style").and_then(Value::as_str)?;
        if style != "primary" && style != "secondary" {
            return None;
        }
        let target = action.get("target")?;
        let kind = target.get("type").and_then(Value::as_str)?;
        let target = if kind == "dismiss" {
            json!({ "type": "dismiss" })
        } else if kind == "app_route"
            && target.get("name").and_then(Value::as_str) == Some("account")
        {
            json!({ "type": "app_route", "name": "account" })
        } else {
            return None;
        };
        actions.push(json!({ "label": label, "style": style, "target": target }));
    }
    let mut projected = json!({
        "id": id,
        "createdAt": created,
        "displayUntil": display,
        "title": title,
        "body": body,
        "actions": actions,
    });
    if let Some(data) = value.get("data") {
        projected["data"] = data.clone();
    }
    Some(projected)
}

fn poll_delay(value: &Value) -> Option<f64> {
    let delay = value.as_f64()?;
    if delay.is_finite() && delay > 0.0 && delay <= 2_147_483.647 {
        Some(delay)
    } else {
        None
    }
}

fn notification_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn decimal(value: &str) -> bool {
    let (mantissa, exponent) = value
        .split_once(['e', 'E'])
        .map_or((value, None), |(mantissa, exponent)| {
            (mantissa, Some(exponent))
        });
    if let Some(exponent) = exponent {
        let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
    }
    let mantissa = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let Some((whole, fraction)) = mantissa.split_once('.') else {
        return !mantissa.is_empty() && mantissa.bytes().all(|byte| byte.is_ascii_digit());
    };
    if whole.is_empty() && fraction.is_empty() {
        return false;
    }
    whole.bytes().all(|byte| byte.is_ascii_digit())
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
}

fn iso_datetime(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    if !bytes[..19]
        .iter()
        .enumerate()
        .all(|(index, byte)| matches!(index, 4 | 7 | 10 | 13 | 16) || byte.is_ascii_digit())
    {
        return false;
    }
    let mut rest = &value[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        rest = &fraction[digits..];
    }
    if rest == "Z" {
        return true;
    }
    let Some(rest) = rest.strip_prefix(['+', '-']) else {
        return false;
    };
    let Some((hours, minutes)) = rest.split_once(':') else {
        return false;
    };
    hours.len() == 2
        && minutes.len() == 2
        && hours
            .bytes()
            .chain(minutes.bytes())
            .all(|byte| byte.is_ascii_digit())
}

fn encode_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
fn token_text(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn header_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn header_value(value: &str) -> bool {
    value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn merge_cookie_values(base: &str, override_cookie: &str) -> String {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for header in [base, override_cookie] {
        for pair in header.split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if let Some(existing) = pairs.iter_mut().find(|(key, _)| key == name) {
                existing.1 = value.trim().to_owned();
            } else {
                pairs.push((name.to_owned(), value.trim().to_owned()));
            }
        }
    }
    pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_grant_must_name_this_origin() {
        let origin = "http://127.0.0.1:9";
        let raw = json!({"version": 1, "token": "tok_visible", "issuer": origin}).to_string();
        assert_eq!(grant_token(&raw, origin).expect("grant"), "tok_visible");
        assert_eq!(
            grant_token("tok_visible", origin).expect("legacy"),
            "tok_visible"
        );
        assert_eq!(
            grant_token(
                &json!({"version": 1, "token": "tok_visible", "issuer": "https://other.example"})
                    .to_string(),
                origin
            ),
            Err("protocol")
        );
    }

    #[test]
    fn profile_drops_an_empty_picture_and_keeps_the_masked_contact() {
        let profile = project_profile(&json!({
            "id": "user-1",
            "email": "a***@example.com",
            "id_profile": { "name": "Ada", "picture": "" }
        }))
        .expect("profile");
        assert_eq!(profile["value"]["name"], "Ada");
        assert_eq!(profile["value"]["contact"], "a***@example.com");
        assert!(profile["value"]["avatarUrl"].is_null());
        assert!(project_profile(&json!({"email": 1})).is_none());
    }

    #[test]
    fn decimal_balances_keep_an_exponent() {
        assert!(decimal("0E-16") && decimal(".5") && decimal("-1.25e+3"));
        assert!(!decimal("") && !decimal("1.2.3") && !decimal("e10"));
    }

    #[test]
    fn deployment_headers_reject_a_reserved_name_and_client_identity_wins() {
        assert!(parse_deployment_headers(r#"{"authorization":"secret"}"#).is_none());
        let deployment = parse_deployment_headers(
            r#"{"x-deployment":"gate","x-client-locale":"deployment","cookie":"gate=1"}"#,
        )
        .expect("headers");
        let headers = client_headers(
            &json!({"0": {"version": "1.2.3", "locale": "zh-CN", "timezoneOffsetSeconds": 28800}}),
            "0",
            client_platform_name("win32"),
            &deployment,
        )
        .expect("client");
        let locale = headers
            .iter()
            .find(|(name, _)| name == "x-client-locale")
            .map(|(_, value)| value.as_str());
        assert_eq!(locale, Some("zh_CN"));
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "x-client-platform" && value == "desktop-win")
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "cookie" && value == "gate=1")
        );
    }

    #[tokio::test]
    async fn a_failed_logout_is_retried() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = Arc::new(Mutex::new(0_u32));
        let counted = Arc::clone(&hits);
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let _ = socket.read(&mut [0_u8; 4096]);
                let attempt = {
                    let mut guard = counted
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *guard += 1;
                    *guard
                };
                let payload = if attempt == 1 {
                    r#"{"code":1}"#
                } else {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{}}}"#
                };
                let status = if attempt == 1 {
                    "500 Server Error"
                } else {
                    "200 OK"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });
        revoke_again(
            &origin,
            "tok_visible",
            &Vec::new(),
            2,
            std::time::Duration::from_millis(1),
            std::time::Duration::from_secs(30),
        )
        .await;
        assert_eq!(
            *hits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            2
        );
    }
}
