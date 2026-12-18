//! Advertised public HTTP(S) root.
//!
//! Upstream `packages/bundle/web-app/src/public-url.ts`. The checks reject what WHATWG URL parsing
//! would otherwise accept, then the path is normalized to end in `/`.

/// A parsed public root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicUrl {
    scheme: String,
    host: String,
    port: Option<u16>,
    path: String,
}

impl PublicUrl {
    /// Bare authority: `host` when no port was written, otherwise `host:port`.
    ///
    /// The host is already lowercase, and an IPv6 host keeps its brackets. A port that was written
    /// stays exact, including a scheme-default port, so the Host fence can tell "any port" from
    /// "this port".
    #[must_use]
    pub fn authority(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// `href`, with a trailing slash on the path and a lowercase scheme and host.
    #[must_use]
    pub fn href(&self) -> String {
        let port = self.port.map(|port| format!(":{port}")).unwrap_or_default();
        format!("{}://{}{}{}", self.scheme, self.host, port, self.path)
    }
}

/// Parse the advertised public HTTP(S) root.
///
/// `label` is the field or flag named in a rejection (`publicUrl` by default, `--public-url` on
/// the command line).
///
/// # Errors
///
/// The value contains ASCII whitespace or controls, is not `http(s)`, has a query or fragment,
/// names no host, carries userinfo, or is not a parseable URL.
pub fn parse_public_url(value: &str, label: &str) -> Result<PublicUrl, String> {
    if value.chars().any(|ch| ch <= ' ' || ch == '\u{007f}') {
        return Err(format!(
            "{label} must not contain ASCII whitespace or control characters"
        ));
    }
    let lower = value.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err(format!(
            "{label} must be an absolute http or https URL of the form http(s)://host[/prefix]"
        ));
    }
    if value.contains('?') || value.contains('#') {
        return Err(format!(
            "{label} must not include a query or fragment (? or #)"
        ));
    }
    let scheme_end = value.find("://").expect("scheme was checked");
    let after = &value[scheme_end + 3..];
    let authority = after.split(['/', '\\']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!(
            "{label} must name a host after http:// or https://"
        ));
    }
    if authority.contains('@') {
        return Err(format!(
            "{label} must not include credentials (a username or password before @, including an empty user)"
        ));
    }
    let (host, port) = split_authority(authority)
        .map_err(|_| format!("{label} must be an absolute http or https URL"))?;
    let raw_path = &after[authority.len()..];
    let mut path = if raw_path.is_empty() {
        "/".to_owned()
    } else {
        raw_path.replace('\\', "/")
    };
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    if !path.ends_with('/') {
        path.push('/');
    }
    Ok(PublicUrl {
        scheme: value[..scheme_end].to_ascii_lowercase(),
        host,
        port,
        path,
    })
}

fn split_authority(authority: &str) -> Result<(String, Option<u16>), ()> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or(())?;
        let host = format!("[{}]", rest[..end].to_ascii_lowercase());
        if host == "[]" || rest[..end].is_empty() {
            return Err(());
        }
        let after = &rest[end + 1..];
        let port = if let Some(port) = after.strip_prefix(':') {
            Some(parse_port(port)?)
        } else if after.is_empty() {
            None
        } else {
            return Err(());
        };
        return Ok((host, port));
    }
    if authority.contains('[') || authority.contains(']') {
        return Err(());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            (host, Some(parse_port(port)?))
        }
        Some(_) => return Err(()),
        None => (authority, None),
    };
    if host.is_empty() {
        return Err(());
    }
    Ok((host.to_ascii_lowercase(), port))
}

fn parse_port(text: &str) -> Result<u16, ()> {
    if text.is_empty() || !text.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(());
    }
    text.parse().map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_roots_and_normalizes_the_trailing_slash() {
        assert_eq!(
            parse_public_url("https://app.example", "publicUrl")
                .unwrap()
                .href(),
            "https://app.example/"
        );
        assert_eq!(
            parse_public_url("https://app.example/ui", "publicUrl")
                .unwrap()
                .href(),
            "https://app.example/ui/"
        );
        assert_eq!(
            parse_public_url("https://app.example:8443/ui", "publicUrl")
                .unwrap()
                .href(),
            "https://app.example:8443/ui/"
        );
        assert_eq!(
            parse_public_url("https://[::1]:8443/ui", "publicUrl")
                .unwrap()
                .href(),
            "https://[::1]:8443/ui/"
        );
        assert_eq!(
            parse_public_url("HTTPS://app.example/UI", "publicUrl")
                .unwrap()
                .href(),
            "https://app.example/UI/"
        );
    }

    #[test]
    fn rejects_the_hazards_whatwg_parsing_accepts() {
        let cases = [
            (
                "/web/ui",
                "publicUrl must be an absolute http or https URL of the form",
            ),
            (
                "https://app.example/ui ",
                "publicUrl must not contain ASCII whitespace or control characters",
            ),
            (
                "https://app.example/ui?x=1",
                "publicUrl must not include a query or fragment",
            ),
            (
                "https:///ui",
                "publicUrl must name a host after http:// or https://",
            ),
            (
                "https://user@example.com/",
                "publicUrl must not include credentials",
            ),
        ];
        for (value, message) in cases {
            let error = parse_public_url(value, "publicUrl").unwrap_err();
            assert!(error.contains(message), "{value} -> {error}");
        }
        let error = parse_public_url("https://[broken/", "publicUrl").unwrap_err();
        assert_eq!(error, "publicUrl must be an absolute http or https URL");
    }
}
