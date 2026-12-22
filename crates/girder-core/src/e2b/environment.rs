//! Remote environment probe and scrubbing (`subprocess-e2b` environment.ts).

use super::{E2BError, Runtime, SandboxInfo, decode_base64, envd};

const BASE64_OK: fn(&str) -> bool = |line| {
    !line.is_empty()
        && line.len() % 4 == 0
        && line.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
        })
};

/// Credential-shaped names dropped from the sandbox environment.
#[must_use]
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("KEY")
        || upper.contains("PASSWORD")
        || upper.contains("SECRET")
        || upper.contains("TOKEN")
}

fn remote_environment_entries(raw: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for entry in raw.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let Some(separator) = entry.find('=') else {
            continue;
        };
        if separator == 0 {
            continue;
        }
        entries.push((
            entry[..separator].to_owned(),
            entry[separator + 1..].to_owned(),
        ));
    }
    entries
}

/// Reads the remote login home and NUL-delimited environment through base64.
pub async fn read_remote_environment(
    runtime: &Runtime,
    info: &SandboxInfo,
) -> Result<String, E2BError> {
    let command = "set -o pipefail; dsh_e2b_passwd=\"$(getent passwd \"$(id -u)\")\"; IFS=: read -r _ _ _ _ _ dsh_e2b_home _ <<<\"$dsh_e2b_passwd\"; test -n \"$dsh_e2b_home\" -a -d \"$dsh_e2b_home\"; printf '%s' \"$dsh_e2b_home\" | base64 -w 0; printf '\\n'; env -0 | base64 -w 0";
    let result = envd::run_control(runtime, info, command, &[]).await?;
    if !result.is_success() {
        return Err(E2BError::Protocol(format!(
            "subprocess-e2b: remote environment probe failed: {}",
            result.stderr
        )));
    }
    let lines: Vec<&str> = result.stdout.trim().split('\n').collect();
    if lines.len() != 2 || !lines.iter().all(|line| BASE64_OK(line)) {
        return Err(E2BError::Protocol(
            "subprocess-e2b: remote environment transport returned invalid base64".to_owned(),
        ));
    }
    let home_bytes = decode_base64(lines[0]).ok_or_else(|| {
        E2BError::Protocol(
            "subprocess-e2b: remote environment transport returned invalid base64".to_owned(),
        )
    })?;
    let env_bytes = decode_base64(lines[1]).ok_or_else(|| {
        E2BError::Protocol(
            "subprocess-e2b: remote environment transport returned invalid base64".to_owned(),
        )
    })?;
    let home = String::from_utf8(home_bytes).map_err(|_| {
        E2BError::Protocol("subprocess-e2b: remote environment is not valid UTF-8".to_owned())
    })?;
    let raw = String::from_utf8(env_bytes).map_err(|_| {
        E2BError::Protocol("subprocess-e2b: remote environment is not valid UTF-8".to_owned())
    })?;
    if !home.starts_with('/') || home.contains('\0') {
        return Err(E2BError::Protocol(format!(
            "subprocess-e2b: remote login home is invalid: {home:?}"
        )));
    }
    let mut environment: std::collections::BTreeMap<String, String> =
        remote_environment_entries(&raw).into_iter().collect();
    environment.insert("HOME".to_owned(), home);
    Ok(environment
        .into_iter()
        .map(|(name, value)| format!("{name}={value}\0"))
        .collect())
}

/// Drops `DSH_*` and credential-shaped names.
#[must_use]
pub fn scrub_remote_environment(raw: &str) -> std::collections::BTreeMap<String, String> {
    let mut environment = std::collections::BTreeMap::new();
    for (name, value) in remote_environment_entries(raw) {
        if name.starts_with("DSH_") || is_sensitive_env_name(&name) {
            continue;
        }
        environment.insert(name, value);
    }
    environment
}

/// Bootstrap-shell overrides: `TERM=dumb` plus empty values for every scrubbed name.
#[must_use]
pub fn bootstrap_environment(raw: &str) -> Vec<(String, String)> {
    let mut environment = vec![("TERM".to_owned(), "dumb".to_owned())];
    for (name, _) in remote_environment_entries(raw) {
        if name.starts_with("DSH_") || is_sensitive_env_name(&name) {
            environment.push((name, String::new()));
        }
    }
    environment
}

/// Overlay explicit entries and serialize a NUL-delimited environment for `env -i`.
pub fn serialize_remote_environment(
    raw: &str,
    explicit: &[(String, Option<String>)],
) -> Result<String, E2BError> {
    let mut environment = scrub_remote_environment(raw);
    for (name, value) in explicit {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            return Err(E2BError::Protocol(
                "subprocess-e2b: environment entries require non-empty NUL-free names without = and NUL-free values"
                    .to_owned(),
            ));
        }
        match value {
            None => {
                environment.remove(name);
            }
            Some(value) => {
                if value.contains('\0') {
                    return Err(E2BError::Protocol(
                        "subprocess-e2b: environment entries require non-empty NUL-free names without = and NUL-free values"
                            .to_owned(),
                    ));
                }
                environment.insert(name.clone(), value.clone());
            }
        }
    }
    Ok(environment
        .into_iter()
        .map(|(name, value)| format!("{name}={value}\0"))
        .collect())
}
