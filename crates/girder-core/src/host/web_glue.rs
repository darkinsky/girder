//! Web bundle glue: advertised URL, plaintext warning, shell variable, and startup handoff.
//!
//! Upstream `packages/bundle/web-app/src/index.ts`. The announcer prints only after the loader has
//! settled and the startup audit has succeeded, once per application root. SSH suppresses the
//! browser open. A failed open replaces the URL with `[login URL]`.

use std::collections::BTreeMap;

use super::public_url::parse_public_url;
use super::webserver::{BindAddressError, bind_url_host, is_loopback_host};

/// One contributed entry URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebEntry {
    /// Label printed before the URL.
    pub label: String,
    /// URL, including any login token.
    pub url: String,
    /// Whether this entry may be opened in a browser.
    pub open: bool,
}

/// Shell variable the web runtime registers when surface context is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellBinding {
    /// Contribution name.
    pub name: &'static str,
    /// Variable name.
    pub variable: String,
    /// Description shown to a shell.
    pub description: &'static str,
    /// Resolved value.
    pub value: String,
}

/// The URL this GUI advertises.
///
/// A public root is normalized to a trailing slash. The listener origin is used as given, which is
/// how a bind URL stays without a forced trailing slash.
///
/// # Errors
///
/// `public_url` is present and not a usable advertised root.
pub fn advertised_url(public_url: Option<&str>, listener_origin: &str) -> Result<String, String> {
    match public_url {
        Some(value) => Ok(parse_public_url(value, "publicUrl")?.href()),
        None => Ok(listener_origin.to_owned()),
    }
}

/// Listener origin from the bind the socket actually holds.
///
/// `protocol` is `http`, `https`, `http:`, or `https:`. The host is the URL form of the bind
/// address, so a zone that no URL can express fails here.
///
/// # Errors
///
/// The bind address cannot be written into a URL.
pub fn listener_origin(protocol: &str, host: &str, port: u16) -> Result<String, String> {
    let host = bind_url_host(host).map_err(|error| match error {
        BindAddressError::ZoneNotExpressible(host) => zone_message(&host),
        other => other.to_string(),
    })?;
    let scheme = protocol.trim_end_matches(':');
    Ok(format!("{scheme}://{host}:{port}"))
}

/// Refuse a zone-bearing bind when no public URL was given.
///
/// # Errors
///
/// `public_url` is absent and `host` carries an interface zone id.
pub fn require_public_url_for_zone(host: &str, public_url: Option<&str>) -> Result<(), String> {
    if public_url.is_some() {
        return Ok(());
    }
    match bind_url_host(host) {
        Err(BindAddressError::ZoneNotExpressible(host)) => Err(zone_message(&host)),
        _ => Ok(()),
    }
}

fn zone_message(host: &str) -> String {
    format!(
        "web-app: bind address {} carries an interface zone id, which no URL can express; pass --public-url with the root browsers actually reach it through",
        serde_json::to_string(host).unwrap_or_else(|_| format!("\"{host}\""))
    )
}

/// Plain-HTTP warning for a non-loopback listener.
///
/// The warning follows the listener, not the advertised URL: an HTTPS public root in front of an
/// HTTP bind still warns.
#[must_use]
pub fn plain_http_warning(protocol: &str, bound_host: &str) -> Option<String> {
    let http = protocol == "http" || protocol == "http:";
    if http && !is_loopback_host(bound_host) {
        Some(format!(
            "dsh web: listening on {bound_host} over plain HTTP; restrict this port to a trusted proxy or network"
        ))
    } else {
        None
    }
}

/// `DSH_WEB_URL`, plus the Girder alias, when surface context is enabled.
#[must_use]
pub fn web_shell_env(surface_context: bool, url: &str) -> Vec<ShellBinding> {
    if !surface_context {
        return Vec::new();
    }
    let description = "Advertised URL of the DeepSeek Harness Web GUI serving this session.";
    vec![
        ShellBinding {
            name: "web-runtime",
            variable: "DSH_WEB_URL".to_owned(),
            description,
            value: url.to_owned(),
        },
        ShellBinding {
            name: "web-runtime",
            variable: "GIRDER_WEB_URL".to_owned(),
            description,
            value: url.to_owned(),
        },
    ]
}

/// Whether this process was launched through SSH.
///
/// Reads `SSH_CONNECTION`, `SSH_CLIENT`, and `SSH_TTY` from the launch environment. A project
/// `.env` is not a launch fact and must not be included in `env`.
#[must_use]
pub fn launched_through_ssh(env: &BTreeMap<String, String>) -> bool {
    super::open_in_app::launched_through_ssh(env)
}

/// Inputs of one startup announcement.
#[derive(Clone, Debug)]
pub struct HandoffPlan {
    /// Print contributed entry lines.
    pub print_url: bool,
    /// Open the first entry that asks to be opened.
    pub open_browser: bool,
    /// The process was launched through SSH.
    pub ssh: bool,
    /// Loader settlement rejected.
    pub loader_failed: bool,
    /// The plugin was disposed before the audit finished.
    pub disposed_before_ready: bool,
    /// `webServer` was gone when the audit finished.
    pub server_gone: bool,
    /// Startup audit failed.
    pub audit_failed: bool,
    /// This application root already announced.
    pub already_announced: bool,
    /// Entries collected from `webserver/entry-url`.
    pub entries: Vec<WebEntry>,
    /// Browser-open failure text. `None` means the open succeeded or was not attempted.
    pub open_error: Option<String>,
    /// The open was cancelled with the handoff. A cancellation is not a launch failure.
    pub open_cancelled: bool,
}

/// What one announcement did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffEffect {
    /// Lines written to stdout, in order.
    pub logs: Vec<String>,
    /// Lines written to stderr.
    pub errors: Vec<String>,
    /// URL passed to the opener, when one was started.
    pub opened: Option<String>,
    /// Whether this root is now marked announced.
    pub announced: bool,
}

/// Apply the startup handoff rules.
#[must_use]
pub fn handoff(plan: &HandoffPlan) -> HandoffEffect {
    let open = plan.open_browser && !plan.ssh;
    if (!plan.print_url && !open)
        || plan.loader_failed
        || plan.disposed_before_ready
        || plan.server_gone
        || plan.audit_failed
        || plan.already_announced
    {
        return HandoffEffect {
            logs: Vec::new(),
            errors: Vec::new(),
            opened: None,
            announced: plan.already_announced,
        };
    }
    let mut logs = Vec::new();
    if plan.print_url {
        for entry in &plan.entries {
            logs.push(format!("{}: {}", entry.label, entry.url));
        }
    }
    let entry = plan.entries.iter().find(|entry| entry.open);
    let mut opened = None;
    let mut errors = Vec::new();
    if open && let Some(entry) = entry {
        logs.push("dsh web: opening the default browser; pass --no-open to disable".to_owned());
        opened = Some(entry.url.clone());
        if !plan.open_cancelled
            && let Some(reason) = &plan.open_error
        {
            let reason = reason.replace(&entry.url, "[login URL]");
            errors.push(format!(
                "web-app: could not open the default browser because {reason}; use the dsh web URL printed at startup"
            ));
        }
    }
    HandoffEffect {
        logs,
        errors,
        opened,
        announced: true,
    }
}

/// Scrub a browser-open failure so the login URL is not repeated on stderr.
#[must_use]
pub fn scrub_open_failure(reason: &str, url: &str) -> String {
    let reason = reason.replace(url, "[login URL]");
    format!(
        "web-app: could not open the default browser because {reason}; use the dsh web URL printed at startup"
    )
}

/// Certificate paths. Named here so the startup parser does not depend on the composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebTlsFiles {
    /// `--tls-cert`.
    pub cert_file: String,
    /// `--tls-key`.
    pub key_file: String,
}

/// What parsing the web command produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebParse {
    /// Help. No service is published.
    Help(String),
    /// Usage error. The message includes Commander's `error: ` prefix.
    Error(String),
    /// Flag service. Omitted flags stay absent.
    Ready(WebReady),
}

/// Flags this invocation named, plus the defaults that are part of the service itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebReady {
    /// Browser open. Defaults to true.
    pub open_browser: bool,
    /// `--host` when present.
    pub host: Option<String>,
    /// `--port` when present.
    pub port: Option<u64>,
    /// `--public-url` when present.
    pub public_url: Option<String>,
    /// Trusted authorities. Empty when the flag was omitted.
    pub trusted_hosts: Vec<String>,
    /// TLS pair when both flags were present.
    pub tls: Option<WebTlsFiles>,
}

impl WebParse {
    /// Exit code when the parse itself ends the process.
    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Help(_) => Some(0),
            Self::Error(_) => Some(1),
            Self::Ready(_) => None,
        }
    }

    /// Stdout. Help is the only successful parse that prints.
    #[must_use]
    pub fn stdout(&self) -> String {
        match self {
            Self::Help(text) => text.clone(),
            Self::Error(_) | Self::Ready(_) => String::new(),
        }
    }

    /// Stderr. Usage errors keep the `error: ` prefix.
    #[must_use]
    pub fn stderr(&self) -> String {
        match self {
            Self::Error(message) => format!("{message}\n"),
            Self::Help(_) | Self::Ready(_) => String::new(),
        }
    }
}

/// Help text for `dsh --profile web`.
#[must_use]
pub fn web_help() -> String {
    "\
Usage: dsh --profile web [options]

Serve the DeepSeek Harness browser UI.

Options:
  -h, --help                 show this help
  --host <host>              bind address: one concrete IPv4 or IPv6 literal of a local interface; wildcard addresses are rejected
  --no-open                  do not open the Web UI in the default browser
  --port <port>              listen port; pass 0 to let the OS pick a free one
  --public-url <url>         advertise this HTTP(S) root in the printed, opened, runtime-context, and DSH_WEB_URL forms; grants no trust
  --trusted-host <authority...>  extra authority the /api browser-trust fence accepts (host or host:port; repeatable)
  --tls-cert <file>          PEM server certificate chain; requires --tls-key
  --tls-key <file>           unencrypted PEM private key; requires --tls-cert

Examples:
  dsh --profile web                          serve on the composed host and port
  dsh --profile web --no-open                serve without opening a browser
  dsh --profile web --port 8080              serve on another port
"
    .to_owned()
}

/// Parse the web flag family.
///
/// A missing host or port stays absent. Consumers apply `127.0.0.1` and `3080`.
#[must_use]
pub fn parse_web(argv: &[String]) -> WebParse {
    let mut host = None;
    let mut port = None;
    let mut public_url = None;
    let mut trusted = Vec::new();
    let mut tls_cert = None;
    let mut tls_key = None;
    let mut open_browser = true;
    let mut index = 0;
    while index < argv.len() {
        let argument = &argv[index];
        if argument == "--help" || argument == "-h" {
            return WebParse::Help(web_help());
        }
        if argument == "--no-open" {
            open_browser = false;
            index += 1;
            continue;
        }
        if argument == "--trusted-host" {
            index += 1;
            let mut any = false;
            while index < argv.len() && !argv[index].starts_with('-') {
                trusted.push(argv[index].clone());
                any = true;
                index += 1;
            }
            if !any {
                return WebParse::Error(
                    "error: option '--trusted-host <authority...>' argument missing".to_owned(),
                );
            }
            continue;
        }
        let valued = matches!(
            argument.as_str(),
            "--host" | "--port" | "--public-url" | "--tls-cert" | "--tls-key"
        );
        if argument.starts_with('-') && !valued {
            return WebParse::Error(format!("error: unknown option '{argument}'"));
        }
        if !valued {
            return WebParse::Error(format!("error: unexpected argument '{argument}'"));
        }
        let Some(value) = argv.get(index + 1).cloned() else {
            return WebParse::Error(format!("error: option '{argument}' argument missing"));
        };
        match argument.as_str() {
            "--host" => host = Some(value),
            "--port" => port = Some(value),
            "--public-url" => public_url = Some(value),
            "--tls-cert" => tls_cert = Some(value),
            "--tls-key" => tls_key = Some(value),
            _ => {}
        }
        index += 2;
    }
    if let Some(host) = host.as_deref() {
        if super::webserver::is_wildcard_host(host) {
            return WebParse::Error(format!(
                "error: --host {host} is an unspecified (wildcard) address, which is not supported: binding every interface would expose remote code execution to the network; bind one concrete IPv4 or IPv6 address instead"
            ));
        }
    }
    let port = if let Some(text) = port {
        if !text.chars().all(|ch| ch.is_ascii_digit()) {
            return WebParse::Error(format!(
                "error: --port must be a number, got {}",
                serde_json::to_string(&text).unwrap_or(text)
            ));
        }
        match text.parse::<u64>() {
            Ok(value) => Some(value),
            Err(_) => {
                return WebParse::Error(format!(
                    "error: --port must be a number, got {}",
                    serde_json::to_string(&text).unwrap_or(text)
                ));
            }
        }
    } else {
        None
    };
    let tls = match (tls_cert, tls_key) {
        (Some(cert_file), Some(key_file)) => Some(WebTlsFiles {
            cert_file,
            key_file,
        }),
        (None, None) => None,
        _ => {
            return WebParse::Error(
                "error: --tls-cert and --tls-key must be supplied together".to_owned(),
            );
        }
    };
    if let Some(url) = &public_url {
        if let Err(error) = super::public_url::parse_public_url(url, "--public-url") {
            return WebParse::Error(format!("error: {error}"));
        }
    }
    for entry in &trusted {
        if let Err(error) = super::request_trust::assert_trusted_authority(entry) {
            return WebParse::Error(format!("error: {error}"));
        }
    }
    WebParse::Ready(WebReady {
        open_browser,
        host,
        port,
        public_url,
        trusted_hosts: trusted,
        tls,
    })
}

/// Consumer defaults applied when the service omitted host and port.
#[must_use]
pub fn web_consumer_config(ready: &WebReady) -> WebReady {
    WebReady {
        host: Some(ready.host.clone().unwrap_or_else(|| "127.0.0.1".to_owned())),
        port: Some(ready.port.unwrap_or(3080)),
        open_browser: ready.open_browser,
        public_url: ready.public_url.clone(),
        trusted_hosts: ready.trusted_hosts.clone(),
        tls: ready.tls.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(label: &str, url: &str, open: bool) -> WebEntry {
        WebEntry {
            label: label.to_owned(),
            url: url.to_owned(),
            open,
        }
    }

    fn plan() -> HandoffPlan {
        HandoffPlan {
            print_url: true,
            open_browser: true,
            ssh: false,
            loader_failed: false,
            disposed_before_ready: false,
            server_gone: false,
            audit_failed: false,
            already_announced: false,
            entries: vec![entry(
                "dsh web",
                "https://public.test/ui/?token=fixture-token",
                true,
            )],
            open_error: None,
            open_cancelled: false,
        }
    }

    #[test]
    fn advertises_a_public_root_and_the_listener_origin() {
        assert_eq!(
            advertised_url(
                Some("https://proxy.example:8443/web"),
                "http://127.0.0.1:4567"
            )
            .unwrap(),
            "https://proxy.example:8443/web/"
        );
        assert_eq!(
            advertised_url(None, "http://127.0.0.1:4567").unwrap(),
            "http://127.0.0.1:4567"
        );
        assert_eq!(
            listener_origin("http:", "127.0.0.1", 4567).unwrap(),
            "http://127.0.0.1:4567"
        );
    }

    #[test]
    fn warns_on_plain_http_even_when_the_public_url_is_https() {
        assert!(plain_http_warning("http:", "127.0.0.1").is_none());
        let warning = plain_http_warning("http:", "10.1.2.3").unwrap();
        assert_eq!(
            warning,
            "dsh web: listening on 10.1.2.3 over plain HTTP; restrict this port to a trusted proxy or network"
        );
        assert!(plain_http_warning("https:", "10.1.2.3").is_none());
        assert!(
            require_public_url_for_zone("fe80::1%lo", None)
                .unwrap_err()
                .contains("interface zone id")
        );
        assert!(require_public_url_for_zone("fe80::1%lo", Some("https://app.example/ui/")).is_ok());
    }

    #[test]
    fn shell_env_uses_the_upstream_name_and_skips_when_surface_context_is_off() {
        assert!(web_shell_env(false, "http://127.0.0.1:4567").is_empty());
        let bindings = web_shell_env(true, "http://127.0.0.1:4567");
        assert_eq!(bindings[0].variable, "DSH_WEB_URL");
        assert_eq!(bindings[1].variable, "GIRDER_WEB_URL");
        assert_eq!(bindings[0].value, "http://127.0.0.1:4567");
    }

    #[test]
    fn prints_and_opens_only_after_startup_is_ready() {
        let effect = handoff(&plan());
        assert_eq!(
            effect.logs,
            vec![
                "dsh web: https://public.test/ui/?token=fixture-token".to_owned(),
                "dsh web: opening the default browser; pass --no-open to disable".to_owned(),
            ]
        );
        assert_eq!(
            effect.opened.as_deref(),
            Some("https://public.test/ui/?token=fixture-token")
        );
        assert!(effect.announced);

        let mut dormant = plan();
        dormant.print_url = false;
        dormant.open_browser = false;
        assert!(handoff(&dormant).logs.is_empty());
        assert!(handoff(&dormant).opened.is_none());

        let mut ssh = plan();
        ssh.ssh = true;
        let effect = handoff(&ssh);
        assert_eq!(effect.logs.len(), 1);
        assert!(effect.opened.is_none());

        let mut closed = plan();
        closed.open_browser = false;
        assert!(handoff(&closed).opened.is_none());
        assert_eq!(handoff(&closed).logs.len(), 1);

        for flag in ["loader_failed", "disposed", "gone", "audit"] {
            let mut pending = plan();
            match flag {
                "loader_failed" => pending.loader_failed = true,
                "disposed" => pending.disposed_before_ready = true,
                "gone" => pending.server_gone = true,
                _ => pending.audit_failed = true,
            }
            let effect = handoff(&pending);
            assert!(effect.logs.is_empty(), "{flag}");
            assert!(!effect.announced, "{flag}");
        }
    }

    #[test]
    fn opens_only_the_first_eligible_entry_and_scrubs_a_failed_launch() {
        let mut many = plan();
        many.entries = vec![
            entry("dsh remote", "https://remote.test/invite", false),
            entry("dsh web", "https://web.test/?token=first", true),
            entry("dsh other", "https://other.test/", true),
        ];
        let effect = handoff(&many);
        assert_eq!(
            effect.logs,
            vec![
                "dsh remote: https://remote.test/invite".to_owned(),
                "dsh web: https://web.test/?token=first".to_owned(),
                "dsh other: https://other.test/".to_owned(),
                "dsh web: opening the default browser; pass --no-open to disable".to_owned(),
            ]
        );
        assert_eq!(
            effect.opened.as_deref(),
            Some("https://web.test/?token=first")
        );

        let mut failed = plan();
        failed.open_error = Some("launcher unavailable".to_owned());
        let effect = handoff(&failed);
        assert_eq!(
            effect.errors,
            vec!["web-app: could not open the default browser because launcher unavailable; use the dsh web URL printed at startup".to_owned()]
        );
        assert!(!effect.errors[0].contains("fixture-token"));

        let mut leaked = plan();
        leaked.open_error =
            Some("could not open https://public.test/ui/?token=fixture-token".to_owned());
        let effect = handoff(&leaked);
        assert!(effect.errors[0].contains("[login URL]"));
        assert!(!effect.errors[0].contains("fixture-token"));

        let mut cancelled = plan();
        cancelled.open_error = Some("browser handoff cancelled".to_owned());
        cancelled.open_cancelled = true;
        assert!(handoff(&cancelled).errors.is_empty());

        let mut again = plan();
        again.already_announced = true;
        assert!(handoff(&again).logs.is_empty());
        assert!(handoff(&again).announced);
    }

    #[test]
    fn ssh_env_ignores_a_project_file() {
        let mut launch = BTreeMap::new();
        assert!(!launched_through_ssh(&launch));
        launch.insert("SSH_TTY".to_owned(), "remote-launch".to_owned());
        assert!(launched_through_ssh(&launch));
        launch.clear();
        launch.insert("SSH_CONNECTION".to_owned(), "remote-launch".to_owned());
        assert!(launched_through_ssh(&launch));
    }

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn web_flags_leave_omitted_host_and_port_to_the_consumer() {
        let WebParse::Ready(ready) = parse_web(&[]) else {
            panic!("ready");
        };
        assert_eq!(ready.open_browser, true);
        assert_eq!(ready.host, None);
        assert_eq!(ready.port, None);
        assert!(ready.trusted_hosts.is_empty());
        let consumer = web_consumer_config(&ready);
        assert_eq!(consumer.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(consumer.port, Some(3080));

        let WebParse::Ready(ready) = parse_web(&args(&[
            "--host",
            "127.0.0.1",
            "--no-open",
            "--port",
            "8080",
            "--trusted-host",
            "lab.internal",
            "lab-2.internal",
            "--trusted-host",
            "10.0.0.9",
            "--tls-cert",
            "fullchain.pem",
            "--tls-key",
            "private-key.pem",
            "--public-url",
            "https://web.example/ui",
        ])) else {
            panic!("ready");
        };
        assert!(!ready.open_browser);
        assert_eq!(ready.port, Some(8080));
        assert_eq!(
            ready.trusted_hosts,
            vec![
                "lab.internal".to_owned(),
                "lab-2.internal".to_owned(),
                "10.0.0.9".to_owned()
            ]
        );
        assert_eq!(ready.public_url.as_deref(), Some("https://web.example/ui"));
        assert!(ready.tls.is_some());
    }

    #[test]
    fn web_help_and_usage_errors() {
        let help = parse_web(&args(&["--help"]));
        let WebParse::Help(text) = &help else {
            panic!("help");
        };
        assert!(text.contains("dsh --profile web"));
        assert!(text.contains("--no-open"));
        assert!(text.contains("--public-url"));
        assert!(text.contains("--trusted-host"));
        assert_eq!(help.exit_code(), Some(0));

        for host in ["0.0.0.0", "::ffff:0.0.0.0"] {
            let error = parse_web(&args(&["--host", host]));
            let WebParse::Error(message) = &error else {
                panic!("error");
            };
            assert!(message.contains(&format!(
                "error: --host {host} is an unspecified (wildcard) address"
            )));
        }
        let error = parse_web(&args(&["--port", "abc"]));
        assert!(
            matches!(error, WebParse::Error(message) if message.contains("--port must be a number"))
        );
        let error = parse_web(&args(&["--tls-cert", "server.pem"]));
        assert!(
            matches!(error, WebParse::Error(message) if message.contains("--tls-cert and --tls-key must be supplied together"))
        );
        let error = parse_web(&args(&["--trusted-host", "https://lab.internal/ui"]));
        assert!(matches!(
            error,
            WebParse::Error(message) if message.contains("is not a bare host[:port] authority")
        ));
        let error = parse_web(&args(&["--public-url", "/web/ui"]));
        assert!(matches!(
            error,
            WebParse::Error(message) if message.contains("error: --public-url must be an absolute http or https URL of the form http(s)://host[/prefix]")
        ));
    }
}
