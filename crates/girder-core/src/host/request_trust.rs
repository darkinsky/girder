//! Browser-trust fence for the web listener.
//!
//! Upstream `packages/client/connection/src/api-request-trust.ts`, fed by the web profile's
//! `--trusted-host` list. Loopback and the listener's bind address are accepted on any port.
//! `--public-url` is also admitted: that host is the authority a browser writes when it follows
//! the advertised root. A missing `Host`, a cross-site fetch, or an `Origin` that is not the same
//! authority is refused. The fence does not establish identity.

use super::public_url::parse_public_url;

/// Headers the fence reads. Absent headers are `None`, including a value that is not UTF-8.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrustHeaders<'a> {
    /// `Host`.
    pub host: Option<&'a str>,
    /// `Origin`.
    pub origin: Option<&'a str>,
    /// `Sec-Fetch-Site`.
    pub sec_fetch_site: Option<&'a str>,
}

/// Authorities and bind address for one listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserTrust {
    /// Bare `host` or `host:port` authorities, already validated, in admission order.
    pub authorities: Vec<String>,
    /// The listener's bind IP, accepted on any port. A zone id is ignored.
    pub bind_host: Option<String>,
    /// `http` or `https`. Default ports are stripped under this scheme.
    pub protocol: String,
}

/// Reject a `--trusted-host` value that is not a canonical bare authority.
///
/// # Errors
///
/// The entry is not `host` or `host:port` in the form WHATWG parsing would leave unchanged, aside
/// from ASCII case.
pub fn assert_trusted_authority(entry: &str) -> Result<(), String> {
    let reject = || {
        format!(
            "client-connection: trustedHosts entry {} is not a bare host[:port] authority",
            serde_json::to_string(entry).unwrap_or_else(|_| format!("\"{entry}\""))
        )
    };
    let Some(parsed) = parse_authority(entry, "http") else {
        return Err(reject());
    };
    let Some(canonical) = canonical_authority(entry, &parsed) else {
        return Err(reject());
    };
    if canonical == entry.to_ascii_lowercase() {
        Ok(())
    } else {
        Err(reject())
    }
}

/// Build the fence for one listen.
///
/// `trusted_hosts` are validated in order. The host of `public_url`, when present, is appended
/// when it is not already listed. A port written in the public URL is exact; a port-less host
/// matches any port.
///
/// # Errors
///
/// A trusted host is not a bare authority, or `public_url` is not a usable advertised root.
pub fn compile_browser_trust(
    trusted_hosts: &[String],
    public_url: Option<&str>,
    bind_host: Option<String>,
    https: bool,
) -> Result<BrowserTrust, String> {
    let mut authorities = Vec::new();
    for entry in trusted_hosts {
        assert_trusted_authority(entry)?;
        let canonical = entry.to_ascii_lowercase();
        if !authorities.iter().any(|have| have == &canonical) {
            authorities.push(canonical);
        }
    }
    if let Some(url) = public_url {
        let authority = parse_public_url(url, "--public-url")?.authority();
        assert_trusted_authority(&authority)?;
        if !authorities.iter().any(|have| have == &authority) {
            authorities.push(authority);
        }
    }
    Ok(BrowserTrust {
        authorities,
        bind_host,
        protocol: if https {
            "https".to_owned()
        } else {
            "http".to_owned()
        },
    })
}

/// Whether one request satisfies the listener's source policy.
///
/// `allow_cross_site` is the OAuth callback exception: an identity-provider redirect arrives with
/// `Sec-Fetch-Site: cross-site`, and only the Host and Origin checks apply there.
#[must_use]
pub fn is_trusted_api_request(
    headers: TrustHeaders<'_>,
    trust: &BrowserTrust,
    allow_cross_site: bool,
) -> bool {
    let Some(host) = headers.host.map(str::trim).filter(|host| !host.is_empty()) else {
        return false;
    };
    let Some(host_url) = parse_authority(host, &trust.protocol) else {
        return false;
    };
    let Some(hostname) = host_url.host_str() else {
        return false;
    };
    if !is_loopback_hostname(hostname)
        && !is_trusted_authority(&host_url, &trust.authorities, &trust.protocol)
        && !is_bind_address(&host_url, trust.bind_host.as_deref())
    {
        return false;
    }
    if !allow_cross_site && headers.sec_fetch_site == Some("cross-site") {
        return false;
    }
    let Some(origin) = headers
        .origin
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
    else {
        return true;
    };
    same_authority_origin(origin, host)
}

fn parse_authority(authority: &str, scheme: &str) -> Option<url::Url> {
    url::Url::parse(&format!("{scheme}://{authority}")).ok()
}

fn canonical_authority(entry: &str, parsed: &url::Url) -> Option<String> {
    let hostname = parsed.host_str()?;
    let port = if let Some(port) = parsed.port() {
        port.to_string()
    } else {
        let other = if parsed.scheme() == "http" {
            "https"
        } else {
            "http"
        };
        parse_authority(entry, other)
            .and_then(|url| url.port())
            .map(|port| port.to_string())
            .unwrap_or_default()
    };
    if port.is_empty() {
        Some(hostname.to_owned())
    } else {
        Some(format!("{hostname}:{port}"))
    }
}

fn url_host(url: &url::Url) -> Option<String> {
    let hostname = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{hostname}:{port}"),
        None => hostname.to_owned(),
    })
}

fn is_trusted_authority(host_url: &url::Url, authorities: &[String], protocol: &str) -> bool {
    let Some(host_name) = host_url.host_str() else {
        return false;
    };
    let Some(host_key) = url_host(host_url) else {
        return false;
    };
    authorities.iter().any(|entry| {
        let Some(entry_url) = parse_authority(entry, protocol) else {
            return false;
        };
        let Some(canonical) = canonical_authority(entry, &entry_url) else {
            return false;
        };
        let Some(entry_name) = entry_url.host_str() else {
            return false;
        };
        if canonical == entry_name {
            entry_name == host_name
        } else {
            url_host(&entry_url).is_some_and(|entry_host| entry_host == host_key)
        }
    })
}

fn is_bind_address(host_url: &url::Url, bind_host: Option<&str>) -> bool {
    let Some(bind_host) = bind_host else {
        return false;
    };
    let address = bind_host.split('%').next().unwrap_or(bind_host);
    let authority = if address.contains(':') && !address.starts_with('[') {
        format!("[{address}]")
    } else {
        address.to_owned()
    };
    parse_authority(&authority, "http")
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|bind_name| host_url.host_str() == Some(bind_name.as_str()))
}

fn is_loopback_hostname(hostname: &str) -> bool {
    if hostname.eq_ignore_ascii_case("localhost") || hostname == "[::1]" {
        return true;
    }
    let parts: Vec<&str> = hostname.split('.').collect();
    parts.len() == 4
        && parts[0] == "127"
        && parts.iter().all(|part| {
            (1..=3).contains(&part.len())
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && part.parse::<u16>().ok().is_some_and(|value| value <= 255)
        })
}

fn same_authority_origin(origin: &str, host: &str) -> bool {
    let Ok(origin_url) = url::Url::parse(origin) else {
        return false;
    };
    let scheme = match origin_url.scheme() {
        "https" => "https",
        "http" => "http",
        _ => return false,
    };
    let Some(host_url) = parse_authority(host, scheme) else {
        return false;
    };
    url_host(&origin_url).is_some_and(|origin_host| {
        url_host(&host_url).is_some_and(|host_key| origin_host == host_key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers<'a>(
        host: Option<&'a str>,
        origin: Option<&'a str>,
        site: Option<&'a str>,
    ) -> TrustHeaders<'a> {
        TrustHeaders {
            host,
            origin,
            sec_fetch_site: site,
        }
    }

    fn trust(authorities: &[&str], bind: Option<&str>, https: bool) -> BrowserTrust {
        compile_browser_trust(
            &authorities
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>(),
            None,
            bind.map(str::to_owned),
            https,
        )
        .expect("authorities")
    }

    #[test]
    fn a_bare_authority_must_survive_parsing_unchanged() {
        for entry in [
            "lab.internal",
            "Lab.Internal",
            "lab.internal:8443",
            "example.com:80",
            "example.com:443",
            "[::1]",
        ] {
            assert_trusted_authority(entry).unwrap_or_else(|error| panic!("{entry}: {error}"));
        }
        for entry in [
            "lab.internal/ui",
            "user@lab.internal",
            " lab.internal",
            "lab.internal:",
            "lab.internal:080",
            "0x7f.0.0.1",
            "",
        ] {
            assert!(
                assert_trusted_authority(entry).is_err(),
                "{entry} should be refused"
            );
        }
    }

    #[test]
    fn the_fence_admits_loopback_bind_trusted_hosts_and_the_public_host() {
        let compiled = compile_browser_trust(
            &["lab.internal:8443".to_owned()],
            Some("https://app.example/ui"),
            Some("10.1.2.3".to_owned()),
            false,
        )
        .expect("compile");
        assert_eq!(
            compiled.authorities,
            vec!["lab.internal:8443".to_owned(), "app.example".to_owned()]
        );
        assert!(is_trusted_api_request(
            headers(Some("127.0.0.1:3080"), None, None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("localhost:9"), None, None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("[::1]:9"), None, None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("10.1.2.3:9"), None, None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("app.example:443"), None, None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("lab.internal:8443"), None, None),
            &compiled,
            false
        ));
        assert!(!is_trusted_api_request(
            headers(Some("lab.internal:9"), None, None),
            &compiled,
            false
        ));
        assert!(!is_trusted_api_request(
            headers(Some("evil.example"), None, None),
            &compiled,
            false
        ));
        assert!(!is_trusted_api_request(
            headers(None, None, None),
            &compiled,
            false
        ));
        assert!(!is_trusted_api_request(
            headers(Some("127.0.0.1"), None, Some("cross-site")),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("127.0.0.1"), None, Some("cross-site")),
            &compiled,
            true
        ));
        assert!(!is_trusted_api_request(
            headers(Some("app.example"), Some("http://evil.example"), None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("app.example"), Some("http://app.example"), None),
            &compiled,
            false
        ));
        assert!(!is_trusted_api_request(
            headers(Some("127.0.0.1"), Some("null"), None),
            &compiled,
            false
        ));
    }

    #[test]
    fn a_portless_trusted_host_matches_any_port() {
        let compiled = trust(&["lab.internal"], None, false);
        assert!(is_trusted_api_request(
            headers(Some("lab.internal:9"), None, None),
            &compiled,
            false
        ));
        assert!(is_trusted_api_request(
            headers(Some("LAB.internal"), None, None),
            &compiled,
            false
        ));
    }
}
