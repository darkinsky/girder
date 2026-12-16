//! The driver [`crate::llm::listing_cache`] was waiting for.
//!
//! The cache decides when a `/models` load is due and whether its answer may be published. This
//! module does the load. OpenAI listings send a bearer token. DeepSeek listings use
//! [`authorize_inference`](girder_core::credentials::deepseek_auth::authorize_inference), so an
//! account grant is sent as `x-dsh-auth-token` when no API key is stored.

use std::time::Duration;

use girder_core::llm::deepseek_files::{ModelListing, parse_model_listing};
use girder_core::llm::deepseek_options::ListingSettings;
use girder_core::llm::listing_cache::{Access, ListingCacheState};
use girder_core::llm::provider_catalog::listing_url;
use girder_core::now_millis;

/// How long one listing request may take when the route did not say.
const DEFAULT_TIMEOUT_MS: f64 = 10_000.0;

/// How old a listing may be before the next access fetches again.
const DEFAULT_MAX_AGE_MS: u64 = 300_000;

/// Fetches `/models` once through the listing cache and returns the published ids.
///
/// # Errors
///
/// Returns the transport or decode message. A missing credential is an error here: the caller that
/// has no key should not call this.
pub async fn fetch_models(
    cache: &mut ListingCacheState<ModelListing>,
    settings: &ListingSettings,
    credential: &str,
) -> Result<Vec<String>, String> {
    Ok(ids_of(
        fetch_model_listing(cache, settings, credential)
            .await?
            .as_ref(),
    ))
}

/// Fetches `/models` once through the listing cache and returns the full decoded [`ModelListing`].
pub async fn fetch_model_listing(
    cache: &mut ListingCacheState<ModelListing>,
    settings: &ListingSettings,
    credential: &str,
) -> Result<Option<ModelListing>, String> {
    let now = now_millis();
    let load = match cache.access(settings, Some(credential), now) {
        Access::Closed => return Err("the model listing cache is closed".to_owned()),
        Access::Unauthenticated => return Err("the model listing has no credential".to_owned()),
        Access::Wait { load } | Access::Immediate { refresh: load } => load,
    };
    let Some(load) = load else {
        return Ok(cache.current().listing.cloned());
    };

    let timeout = Duration::from_millis(load.timeout_ms.max(1.0) as u64);
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(&load.url)
        .bearer_auth(credential)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body = response.text().await.map_err(|error| error.to_string())?;
    let outcome = if !status.is_success() {
        Err(format!("GET {} returned {status}: {body}", load.url))
    } else {
        match serde_json::from_str(&body) {
            Ok(value) => parse_model_listing(&value).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        }
    };
    let failed = outcome.as_ref().err().cloned();
    let url = load.url.clone();
    let settlement = cache.settle(load.generation, outcome, &url, settings, now_millis());
    if let Some(message) = failed {
        return Err(settlement.warning.unwrap_or(message));
    }
    Ok(cache.current().listing.cloned())
}

/// Discovers models from a credential/env lookup with a bounded 3s startup timeout.
pub async fn discover_listing_from_lookup(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<ModelListing>, String> {
    let protocol = lookup("GIRDER_PROTOCOL").unwrap_or_else(|| "anthropic".to_owned());
    if protocol == "openai" {
        let Some((credential, base)) = openai_credential_and_base(&lookup) else {
            return Ok(None);
        };
        let settings = ListingSettings {
            url: base,
            timeout_ms: 3_000.0,
            max_age_ms: DEFAULT_MAX_AGE_MS,
        };
        let mut cache = ListingCacheState::new();
        return fetch_model_listing(&mut cache, &settings, &credential).await;
    }
    let url = deepseek_models_url(&deepseek_base(&lookup));
    let key = deepseek_key(&lookup);
    fetch_deepseek_model_listing_timeout(&url, &key, 3_000.0).await
}

/// Fetches a DeepSeek `/models` URL with the same headers chat would send.
///
/// A 401 on an account token calls [`InferenceAuth::reject`](girder_core::credentials::deepseek_auth::InferenceAuth::reject).
/// No usable credential returns `Ok(None)` and does not open a connection.
pub async fn fetch_deepseek_model_listing(
    url: &str,
    fallback_key: &str,
) -> Result<Option<ModelListing>, String> {
    fetch_deepseek_model_listing_timeout(url, fallback_key, DEFAULT_TIMEOUT_MS).await
}

async fn fetch_deepseek_model_listing_timeout(
    url: &str,
    fallback_key: &str,
    timeout_ms: f64,
) -> Result<Option<ModelListing>, String> {
    let auth =
        girder_core::credentials::deepseek_auth::authorize_inference(url, fallback_key, None)
            .await
            .map_err(|error| error.to_string())?;
    if !auth.has_secret() {
        return Ok(None);
    }
    let settings = ListingSettings {
        url: url.to_owned(),
        timeout_ms,
        max_age_ms: DEFAULT_MAX_AGE_MS,
    };
    let mut cache = ListingCacheState::new();
    let now = now_millis();
    let scope = auth
        .headers
        .iter()
        .map(|(_, value)| value.as_str())
        .find(|value| !value.is_empty())
        .unwrap_or("");
    let load = match cache.access(&settings, Some(scope), now) {
        Access::Closed => return Err("the model listing cache is closed".to_owned()),
        Access::Unauthenticated => return Err("the model listing has no credential".to_owned()),
        Access::Wait { load } | Access::Immediate { refresh: load } => load,
    };
    let Some(load) = load else {
        return Ok(cache.current().listing.cloned());
    };
    let timeout = Duration::from_millis(load.timeout_ms.max(1.0) as u64);
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(&load.url);
    for (name, value) in &auth.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    let status = response.status();
    let body = response.text().await.map_err(|error| error.to_string())?;
    if status.as_u16() == 401 {
        auth.reject().await;
    }
    let outcome = if !status.is_success() {
        Err(format!("GET {} returned {status}: {body}", load.url))
    } else {
        match serde_json::from_str(&body) {
            Ok(value) => parse_model_listing(&value).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        }
    };
    let failed = outcome.as_ref().err().cloned();
    let fetched = load.url.clone();
    let settlement = cache.settle(load.generation, outcome, &fetched, &settings, now_millis());
    if let Some(message) = failed {
        return Err(settlement.warning.unwrap_or(message));
    }
    Ok(cache.current().listing.cloned())
}

/// Discovers models from the environment with a bounded 3s startup timeout.
pub async fn discover_listing_from_env() -> Result<Option<ModelListing>, String> {
    discover_listing_from_lookup(|name| std::env::var(name).ok()).await
}

/// Reads the deployment's key and base URL, fetches `/models`, and prints how many came back.
///
/// No key is success and prints nothing: an offline prompt is the normal case.
///
/// # Errors
///
/// Returns the fetch failure. The caller prints it and continues; a listing outage does not stop a turn.
pub async fn refresh_from_env() -> Result<(), String> {
    let protocol = std::env::var("GIRDER_PROTOCOL").unwrap_or_else(|_| "anthropic".to_owned());
    if protocol == "openai" {
        let Some((credential, base)) = openai_credential_and_base(|name| std::env::var(name).ok())
        else {
            return Ok(());
        };
        let settings = ListingSettings {
            url: base,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_age_ms: DEFAULT_MAX_AGE_MS,
        };
        let mut cache = ListingCacheState::new();
        let ids = fetch_models(&mut cache, &settings, &credential).await?;
        let shown: Vec<&str> = ids.iter().take(8).map(String::as_str).collect();
        eprintln!(
            "[models] {} from {} ({})",
            ids.len(),
            settings.url,
            shown.join(", ")
        );
        return Ok(());
    }
    let url = deepseek_models_url(&deepseek_base(|name| std::env::var(name).ok()));
    let key = deepseek_key(|name| std::env::var(name).ok());
    let Some(listing) = fetch_deepseek_model_listing(&url, &key).await? else {
        return Ok(());
    };
    let ids = ids_of(Some(&listing));
    let shown: Vec<&str> = ids.iter().take(8).map(String::as_str).collect();
    eprintln!("[models] {} from {url} ({})", ids.len(), shown.join(", "));
    Ok(())
}

fn openai_credential_and_base(lookup: impl Fn(&str) -> Option<String>) -> Option<(String, String)> {
    let key = lookup("OPENAI_API_KEY").or_else(|| lookup("GIRDER_OPENAI_API_KEY"))?;
    if key.trim().is_empty() {
        return None;
    }
    let base = lookup("OPENAI_BASE_URL").unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
    Some((key, listing_url(&base, "openai-completions")))
}

fn deepseek_base(lookup: impl Fn(&str) -> Option<String>) -> String {
    lookup("DEEPSEEK_BASE_URL")
        .or_else(|| lookup("ANTHROPIC_BASE_URL"))
        .unwrap_or_else(|| girder_core::llm::deepseek::DEFAULT_BASE_URL.to_owned())
}

fn deepseek_key(lookup: impl Fn(&str) -> Option<String>) -> String {
    girder_core::llm::deepseek::DeepSeekConfig::from_values(lookup)
        .map(|config| config.api_key)
        .unwrap_or_default()
}

/// The OpenAI-compatible model list for a DeepSeek messages root.
///
/// Chat lives at `{origin}/anthropic/messages`. The list does not: it is `{origin}/models`. Asking
/// `{origin}/anthropic/models` is a 404, which is what a base of
/// `https://api.deepseek.com/anthropic` produced.
fn deepseek_models_url(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/anthropic")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed);
    format!("{}/models", root.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::deepseek_models_url;

    #[test]
    fn an_anthropic_messages_root_lists_at_the_origin() {
        assert_eq!(
            deepseek_models_url("https://api.deepseek.com/anthropic"),
            "https://api.deepseek.com/models"
        );
        assert_eq!(
            deepseek_models_url("https://api.deepseek.com/v1/"),
            "https://api.deepseek.com/models"
        );
    }

    #[tokio::test]
    async fn an_account_grant_lists_models_with_the_account_token() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(String::new()));
        let recorded = Arc::clone(&seen);
        std::thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut bytes = [0_u8; 2048];
            let _ = socket.read(&mut bytes);
            *recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                String::from_utf8_lossy(&bytes).into_owned();
            let body = r#"{"data":[{"id":"deepseek-chat"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
        });
        let store = Arc::new(girder_core::credentials::account::MemoryCredentialSource::new());
        use girder_core::credentials::account::CredentialSource as _;
        store
            .write_record(
                girder_core::credentials::account::ACCOUNT_GRANT_KEY,
                &girder_core::credentials::account::CredentialRecord {
                    kind: "grant".to_owned(),
                    payload: serde_json::json!({
                        "version": 1,
                        "token": "tok_visible",
                        "issuer": origin,
                    }),
                },
            )
            .expect("grant");
        let hub = Arc::new(
            girder_core::credentials::account_signin::Hub::with_transport(
                Some(origin.clone()),
                store.clone(),
                girder_core::credentials::account_rpc::AccountTransport {
                    inference_origin: Some(origin.clone()),
                    ..girder_core::credentials::account_rpc::AccountTransport::default()
                },
            ),
        );
        let auth = Arc::new(girder_core::credentials::deepseek_auth::DeepSeekAuth::new(
            store,
            Some(hub),
        ));
        let url = format!("{origin}/models");
        let listing = girder_core::credentials::deepseek_auth::scope(
            auth,
            super::fetch_deepseek_model_listing(&url, ""),
        )
        .await
        .expect("list");
        let listing = listing.expect("models");
        assert_eq!(listing.entries[0].id, "deepseek-chat");
        let traffic = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            traffic.contains("x-dsh-auth-token: tok_visible"),
            "{traffic}"
        );
        assert!(!traffic.to_ascii_lowercase().contains("authorization:"));
    }
}

fn ids_of(listing: Option<&ModelListing>) -> Vec<String> {
    listing
        .map(|listing| {
            listing
                .entries
                .iter()
                .map(|entry| entry.id.clone())
                .collect()
        })
        .unwrap_or_default()
}
