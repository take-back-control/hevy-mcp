//! Process-level configuration. Hevy credentials are request-scoped and are
//! deliberately absent from this module.

use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use anyhow::{Context, Result};

use crate::tool_access::{self, ToolAccess};

const ENV_HEVY_BASE_URL: &str = "HEVY_MCP_HEVY_BASE_URL";
pub const ENV_BIND_ADDR: &str = "HEVY_MCP_BIND_ADDR";
pub const ENV_METRICS_BIND_ADDR: &str = "HEVY_MCP_METRICS_BIND_ADDR";
const ENV_POD_IP: &str = "POD_IP";
const ENV_RATE_LIMIT_READS: &str = "HEVY_MCP_RATE_LIMIT_READS_PER_MIN";
const ENV_RATE_LIMIT_WRITES: &str = "HEVY_MCP_RATE_LIMIT_WRITES_PER_MIN";
const ENV_ALLOWED_HOSTS: &str = "HEVY_MCP_ALLOWED_HOSTS";
const ENV_ALLOWED_ORIGINS: &str = "HEVY_MCP_ALLOWED_ORIGINS";
pub const ENV_LOG_FORMAT: &str = "HEVY_MCP_LOG_FORMAT";

/// Every setting that starts with `HEVY_MCP_`.
const KNOWN_SETTINGS: &[&str] = &[
    ENV_HEVY_BASE_URL,
    ENV_BIND_ADDR,
    ENV_METRICS_BIND_ADDR,
    ENV_RATE_LIMIT_READS,
    ENV_RATE_LIMIT_WRITES,
    ENV_ALLOWED_HOSTS,
    ENV_ALLOWED_ORIGINS,
    ENV_LOG_FORMAT,
    tool_access::ENV_READ_ONLY,
    tool_access::ENV_TOOLS,
    tool_access::ENV_DISABLED_TOOLS,
];

const DEFAULT_HEVY_BASE_URL: &str = "https://api.hevyapp.com";
const DEFAULT_RATE_LIMIT_READS: u32 = 60;
const DEFAULT_RATE_LIMIT_WRITES: u32 = 30;
// Loopback only. The public origin a deployment answers on is deployment
// configuration and belongs in `HEVY_MCP_ALLOWED_HOSTS`, not in a published
// source file — this repository is public. A deployment that does not set the
// variable serves loopback and rejects everything else with 403, which is the
// safe direction to fail.
const DEFAULT_ALLOWED_HOSTS: &[&str] = &["localhost", "127.0.0.1", "::1"];

#[derive(Clone, Debug)]
pub struct Config {
    /// Hevy API base URL without a trailing slash.
    pub hevy_base_url: String,
    pub bind_addr: SocketAddr,
    pub metrics_bind_addr: SocketAddr,
    pub rate_limit_reads_per_min: u32,
    pub rate_limit_writes_per_min: u32,
    pub allowed_hosts: Vec<String>,
    /// Browser `Origin` values the MCP endpoint accepts, from
    /// `HEVY_MCP_ALLOWED_ORIGINS`. `None` means the default computed by
    /// [`Self::mcp_allowed_origins`]. A request without an `Origin` header is
    /// never refused on this ground: non-browser clients do not send one.
    pub allowed_origins: Option<Vec<String>>,
    /// Which tools are offered. See [`crate::tool_access`].
    pub tool_access: ToolAccess,
}

impl Config {
    pub fn new(hevy_base_url: impl Into<String>, bind_addr: SocketAddr) -> Self {
        Self {
            hevy_base_url: strip_trailing_slash(hevy_base_url.into()),
            bind_addr,
            metrics_bind_addr: SocketAddr::from(([127, 0, 0, 1], 9090)),
            rate_limit_reads_per_min: DEFAULT_RATE_LIMIT_READS,
            rate_limit_writes_per_min: DEFAULT_RATE_LIMIT_WRITES,
            allowed_hosts: default_allowed_hosts(),
            allowed_origins: None,
            tool_access: ToolAccess::default(),
        }
    }

    /// The `Origin` values the MCP endpoint accepts (MCP Streamable HTTP:
    /// servers MUST validate `Origin` against DNS rebinding from a browser).
    ///
    /// `HEVY_MCP_ALLOWED_ORIGINS` when set. Otherwise the public origin, which
    /// this server knows as its non-loopback `allowed_hosts` served over
    /// `https`, plus `http` and `https` loopback on any port.
    #[must_use]
    pub fn mcp_allowed_origins(&self) -> Vec<String> {
        if let Some(explicit) = &self.allowed_origins {
            return explicit.iter().map(|origin| any_port(origin)).collect();
        }
        let mut origins: Vec<String> = self
            .allowed_hosts
            .iter()
            .filter(|host| !DEFAULT_ALLOWED_HOSTS.contains(&host.as_str()))
            .map(|host| any_port(&format!("https://{host}")))
            .collect();
        for scheme in ["http", "https"] {
            for host in ["localhost", "127.0.0.1", "[::1]"] {
                origins.push(format!("{scheme}://{host}:*"));
            }
        }
        origins
    }

    /// Where clients connect: the first name in `allowed_hosts` that is neither
    /// loopback nor internal to a cluster, or loopback when there is none.
    #[must_use]
    pub fn public_address(&self) -> String {
        self.allowed_hosts
            .iter()
            .find(|host| {
                let name = host
                    .strip_prefix('[')
                    .and_then(|rest| rest.split(']').next())
                    .or_else(|| host.split(':').next().filter(|name| !name.is_empty()))
                    .unwrap_or(host);
                !DEFAULT_ALLOWED_HOSTS.contains(&name)
                    && ![".local", ".svc", ".internal"]
                        .iter()
                        .any(|end| name.ends_with(end))
            })
            .map_or_else(
                || format!("http://localhost:{}/mcp", self.bind_addr.port()),
                |host| format!("https://{host}/mcp"),
            )
    }

    pub fn from_env() -> Result<Self> {
        let hevy_base_url =
            std::env::var(ENV_HEVY_BASE_URL).unwrap_or_else(|_| DEFAULT_HEVY_BASE_URL.to_owned());
        let bind_addr_string =
            std::env::var(ENV_BIND_ADDR).unwrap_or_else(|_| "0.0.0.0:3000".to_owned());
        let bind_addr = SocketAddr::from_str(&bind_addr_string)
            .with_context(|| format!("invalid {ENV_BIND_ADDR}: {bind_addr_string}"))?;

        let mut config = Self::new(hevy_base_url, bind_addr);
        config.metrics_bind_addr = resolve_metrics_bind_addr(
            std::env::var(ENV_METRICS_BIND_ADDR).ok().as_deref(),
            std::env::var(ENV_POD_IP).ok().as_deref(),
        )?;
        config.tool_access = ToolAccess::from_env()?;
        config.rate_limit_reads_per_min =
            parse_rate_limit(ENV_RATE_LIMIT_READS, DEFAULT_RATE_LIMIT_READS)?;
        config.rate_limit_writes_per_min =
            parse_rate_limit(ENV_RATE_LIMIT_WRITES, DEFAULT_RATE_LIMIT_WRITES)?;
        config.allowed_hosts = parse_allowed_hosts(std::env::var(ENV_ALLOWED_HOSTS).ok())?;
        config.allowed_origins = std::env::var(ENV_ALLOWED_ORIGINS)
            .ok()
            .filter(|raw| !raw.trim().is_empty())
            .map(|raw| parse_allowed_origins(&raw))
            .transpose()?;
        Ok(config)
    }
}

/// The names in `names` that look like a setting of this server but are none,
/// such as a misspelled one.
pub fn unknown_settings(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut unknown: Vec<String> = names
        .filter(|name| name.starts_with("HEVY_MCP_") && !KNOWN_SETTINGS.contains(&name.as_str()))
        .collect();
    without_service_links("HEVY_MCP_", &mut unknown);
    unknown.sort();
    unknown
}

/// Kubernetes sets `…SERVICE_HOST`, `…PORT` and more by itself where a Service
/// has the name of this server.
fn without_service_links(prefix: &str, names: &mut Vec<String>) {
    if names.contains(&format!("{prefix}SERVICE_HOST")) {
        names.retain(|name| {
            let rest = &name[prefix.len()..];
            !rest.starts_with("SERVICE_") && !rest.starts_with("PORT")
        });
    }
}

#[cfg(test)]
#[test]
fn what_kubernetes_adds_is_not_called_unknown() {
    let left = |names: &[&str]| {
        let mut names = names.iter().map(|name| format!("X_{name}")).collect();
        without_service_links("X_", &mut names);
        names
    };
    let added = ["SERVICE_HOST", "SERVICE_PORT_HTTP", "PORT", "PORT_80_TCP"];
    assert!(left(&added).is_empty());
    assert_eq!(left(&["SERVICE_HOST", "READONLY"]), ["X_READONLY"]);
    assert_eq!(left(&["PORT"]), ["X_PORT"]);
}

/// An origin without a port allows every port. rmcp wants that said with `:*`:
/// it warns about a bare one and will stop matching other ports.
fn any_port(origin: &str) -> String {
    let bare = !origin.ends_with(":*")
        && origin
            .parse::<http::Uri>()
            .is_ok_and(|uri| uri.scheme().is_some() && uri.port().is_none());
    format!("{origin}{}", if bare { ":*" } else { "" })
}

fn resolve_metrics_bind_addr(
    explicit_addr: Option<&str>,
    pod_ip: Option<&str>,
) -> Result<SocketAddr> {
    if let Some(address) = explicit_addr {
        return SocketAddr::from_str(address)
            .with_context(|| format!("invalid {ENV_METRICS_BIND_ADDR}: {address}"));
    }
    let ip = pod_ip.map_or(Ok(IpAddr::from([127, 0, 0, 1])), |ip| {
        IpAddr::from_str(ip).with_context(|| format!("invalid {ENV_POD_IP}: {ip}"))
    })?;
    Ok(SocketAddr::new(ip, 9090))
}

fn parse_rate_limit(key: &str, default: u32) -> Result<u32> {
    match std::env::var(key) {
        Err(_) => Ok(default),
        Ok(raw) => {
            let value: u32 = raw
                .trim()
                .parse()
                .with_context(|| format!("{key} must be a positive integer, got: {raw}"))?;
            if value == 0 {
                anyhow::bail!("{key} must be > 0");
            }
            Ok(value)
        }
    }
}

fn parse_allowed_hosts(raw: Option<String>) -> Result<Vec<String>> {
    let Some(raw) = raw else {
        return Ok(default_allowed_hosts());
    };
    let hosts: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect();
    if hosts.is_empty() {
        anyhow::bail!("{ENV_ALLOWED_HOSTS} must contain at least one host");
    }
    if hosts
        .iter()
        .any(|host| host.chars().any(char::is_whitespace))
    {
        anyhow::bail!("{ENV_ALLOWED_HOSTS} entries must not contain whitespace");
    }
    if let Some(host) = hosts.iter().find(|host| host.contains('/')) {
        anyhow::bail!(
            "{ENV_ALLOWED_HOSTS} takes host names without https:// and without a path, such as hevy-mcp.example.org, got: {host}"
        );
    }
    Ok(hosts)
}

/// Comma-separated origins. Each is `null` or carries a scheme
/// (`https://host[:port]`); a bare host is refused rather than guessed at.
fn parse_allowed_origins(raw: &str) -> Result<Vec<String>> {
    let origins: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| origin.trim_end_matches('/').to_owned())
        .collect();
    if origins.is_empty() {
        anyhow::bail!("{ENV_ALLOWED_ORIGINS} must contain at least one origin");
    }
    for origin in &origins {
        if origin != "null" && (!origin.contains("://") || origin.chars().any(char::is_whitespace))
        {
            anyhow::bail!(
                "{ENV_ALLOWED_ORIGINS} entries must be `null` or scheme://host[:port], got: {origin}"
            );
        }
    }
    Ok(origins)
}

fn default_allowed_hosts() -> Vec<String> {
    DEFAULT_ALLOWED_HOSTS
        .iter()
        .map(|host| (*host).to_owned())
        .collect()
}

fn strip_trailing_slash(mut value: String) -> String {
    while value.ends_with('/') {
        value.pop();
    }
    value
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config::new(
            "https://api.hevyapp.com/",
            SocketAddr::from(([0, 0, 0, 0], 3000)),
        )
    }

    #[test]
    fn the_public_address_is_no_internal_or_loopback_name() {
        let address = |hosts: &[&str]| {
            let mut config = Config::new(
                DEFAULT_HEVY_BASE_URL.to_owned(),
                "0.0.0.0:3000".parse().unwrap(),
            );
            config.allowed_hosts = hosts.iter().map(|h| (*h).to_owned()).collect();
            config.public_address()
        };
        let internal = "hevy.mcp.svc.cluster.local";
        assert_eq!(
            address(&["localhost", internal, "hevy.example.org"]),
            "https://hevy.example.org/mcp"
        );
        for only in ["[::1]:3000", "127.0.0.1:3000", "::1", internal] {
            assert_eq!(address(&[only]), "http://localhost:3000/mcp", "{only}");
        }
    }

    #[test]
    fn constructor_normalizes_url_and_defaults_to_loopback_hosts_only() {
        let config = config();
        assert_eq!(config.hevy_base_url, "https://api.hevyapp.com");
        // Loopback and nothing else. This file is published, so a
        // deployment's public origin belongs in `HEVY_MCP_ALLOWED_HOSTS`
        // rather than here, and an exact match is what keeps one from being
        // added back for convenience.
        assert_eq!(config.allowed_hosts, ["localhost", "127.0.0.1", "::1"]);
    }

    #[test]
    fn allowed_origins_default_to_the_public_host_and_loopback() {
        let mut config = config();
        assert!(config.allowed_origins.is_none());
        assert_eq!(config.mcp_allowed_origins().len(), 6);
        config.allowed_hosts = vec!["mcp.example.test".to_owned(), "localhost".to_owned()];
        let origins = config.mcp_allowed_origins();
        assert_eq!(origins[0], "https://mcp.example.test:*");
        assert!(origins.contains(&"http://localhost:*".to_owned()));
        assert!(origins.contains(&"https://[::1]:*".to_owned()));
        assert_eq!(origins.len(), 7, "{origins:?}");
    }

    #[test]
    fn parses_explicit_allowed_origins() {
        assert_eq!(
            parse_allowed_origins("https://one.test, null ,http://two.test:8080/").unwrap(),
            ["https://one.test", "null", "http://two.test:8080"]
        );
        assert!(parse_allowed_origins(" , ").is_err());
        assert!(parse_allowed_origins("one.test").is_err());
        let mut config = config();
        config.allowed_origins = Some(
            [
                "https://a.test",
                "https://b.test:8443",
                "https://c.test:*",
                "null",
            ]
            .map(str::to_owned)
            .to_vec(),
        );
        assert_eq!(
            config.mcp_allowed_origins(),
            [
                "https://a.test:*",
                "https://b.test:8443",
                "https://c.test:*",
                "null"
            ]
        );
    }

    #[test]
    fn parses_explicit_allowed_hosts() {
        assert_eq!(
            parse_allowed_hosts(Some("one.test, two.test".to_owned())).unwrap(),
            vec!["one.test", "two.test"]
        );
        assert!(parse_allowed_hosts(Some(" , ".to_owned())).is_err());
        assert!(parse_allowed_hosts(Some("[::1]:3000,one.test:8443".to_owned())).is_ok());
        for url in ["https://one.test", "one.test/mcp"] {
            let error = parse_allowed_hosts(Some(format!("two.test,{url}"))).unwrap_err();
            assert!(
                error.to_string().ends_with(&format!("got: {url}")),
                "{error}"
            );
        }
    }

    #[test]
    fn metrics_address_follows_the_pod_ip() {
        for (explicit, pod_ip, expected) in [
            (None, None, "127.0.0.1:9090"),
            (None, Some("192.0.2.1"), "192.0.2.1:9090"),
            (None, Some("2001:db8::1"), "[2001:db8::1]:9090"),
            (Some("[::]:9100"), Some("192.0.2.1"), "[::]:9100"),
        ] {
            assert_eq!(
                resolve_metrics_bind_addr(explicit, pod_ip)
                    .unwrap()
                    .to_string(),
                expected
            );
        }
    }

    #[test]
    fn only_a_misspelled_setting_is_unknown() {
        let documented: Vec<String> = include_str!("../.env.example")
            .lines()
            .filter_map(|line| line.trim_start_matches("# ").split_once('='))
            .map(|(name, _)| name.to_owned())
            .filter(|name| name.starts_with("HEVY_MCP_"))
            .collect();
        assert!(documented.len() > 5, "{documented:?}");
        let misspelled = format!("HEVY_MCP_{}", "READONLY");
        let names = documented
            .into_iter()
            .chain([misspelled.clone(), "PATH".to_owned()]);
        assert_eq!(unknown_settings(names), [misspelled]);
    }

    /// Every setting in the code is in the README table, and the other way round.
    #[test]
    fn the_readme_lists_every_setting() {
        let sources = [
            include_str!("config.rs"),
            include_str!("main.rs"),
            include_str!("tool_access.rs"),
        ];
        let mut in_code: Vec<&str> = sources
            .iter()
            .flat_map(|source| source.split('"'))
            .filter(|text| {
                text.strip_prefix("HEVY_MCP_").is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                })
            })
            .collect();
        in_code.sort_unstable();
        in_code.dedup();
        let mut in_readme: Vec<&str> = include_str!("../README.md")
            .lines()
            .filter_map(|line| {
                line.strip_prefix("| `")?
                    .split_once('`')
                    .map(|(name, _)| name)
            })
            .filter(|name| name.starts_with("HEVY_MCP_"))
            .collect();
        in_readme.sort_unstable();
        assert_eq!(in_code, in_readme);
        let mut known = KNOWN_SETTINGS.to_vec();
        known.sort_unstable();
        assert_eq!(known, in_readme);
    }
}
