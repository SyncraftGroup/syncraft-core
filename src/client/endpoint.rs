//! Server address discovery.
//!
//! A user may enter either a full URL (`https://mc.example.com:3000`) or a
//! bare hostname (`mc.example.com`). Bare hostnames are resolved through:
//!
//! 1. `_syncraft._tcp.<host>` (the syncraft HTTP endpoint);
//! 2. `_minecraft._tcp.<host>` (fallback, so one SRV record can serve both);
//! 3. `https://<host>:443`.
//!
//! The SRV target is intentionally not used as the HTTP host: TLS
//! certificates, `authlib-injector` and the server's public identity all belong
//! to the hostname the user typed. The SRV record contributes the **port**;
//! the original host contributes the identity.

use std::{cmp::Reverse, net::IpAddr, time::Duration};

use console_info::msgs;
use hickory_resolver::TokioResolver;
use reqwest::Url;

use crate::Error;

const SRV_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointSource {
    /// The user supplied a scheme and/or port.
    Explicit,
    /// `_syncraft._tcp` supplied the port.
    SyncraftSrv,
    /// `_syncraft._tcp` was absent; `_minecraft._tcp` supplied the port.
    MinecraftSrv,
    /// No SRV record; the normal HTTPS port was used.
    DefaultHttps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEndpoint {
    /// The address as the user entered it, without a trailing slash. This is
    /// the stable identity used for server-key pinning and display.
    pub link: String,
    /// HTTP API base including the resolved scheme, host and port.
    pub api: String,
    /// Host used in the Minecraft handshake. This is the user-facing host, not
    /// the SRV target.
    pub host: String,
    /// Port used for both the HTTP API and Minecraft unless a manifest overrides
    /// the latter.
    pub port: u16,
    pub source: EndpointSource,
}

impl ServerEndpoint {
    pub fn yggdrasil(&self) -> String {
        format!("{}/yggdrasil", self.api.trim_end_matches('/'))
    }

    pub fn game_address(&self) -> String {
        format_authority(&self.host, self.port)
    }
}

#[derive(Debug)]
struct ParsedLink {
    link: String,
    scheme: Option<String>,
    host: String,
    port: Option<u16>,
    port_explicit: bool,
    path: String,
}

/// Resolve a user-entered server address. This may perform a DNS SRV lookup
/// but never connects to the server.
pub async fn resolve(input: &str) -> Result<ServerEndpoint, Error> {
    let parsed = parse_link(input)?;

    // An explicit port is a direct path: never second-guess it with DNS.
    if let Some(port) = parsed.port {
        let scheme = parsed
            .scheme
            .as_deref()
            .unwrap_or(if port == 443 { "https" } else { "http" });
        let api = format!(
            "{scheme}://{}{}",
            format_authority(&parsed.host, port),
            parsed.path
        );
        return Ok(ServerEndpoint {
            link: parsed.link,
            api,
            host: parsed.host,
            port,
            source: EndpointSource::Explicit,
        });
    }

    // No explicit port: ask DNS for a service record. This also applies to
    // `https://host` / `http://host` without a port, so the chosen scheme is
    // preserved while SRV supplies the port.
    let scheme = parsed.scheme.as_deref().unwrap_or("https");
    if !is_ip_or_localhost(&parsed.host) {
        if let Some(port) = lookup_srv_port("_syncraft._tcp", &parsed.host).await? {
            return Ok(ServerEndpoint {
                api: format!(
                    "{scheme}://{}{}",
                    format_authority(&parsed.host, port),
                    parsed.path
                ),
                link: parsed.link,
                host: parsed.host,
                port,
                source: EndpointSource::SyncraftSrv,
            });
        }

        if let Some(port) = lookup_srv_port("_minecraft._tcp", &parsed.host).await? {
            return Ok(ServerEndpoint {
                api: format!(
                    "{scheme}://{}{}",
                    format_authority(&parsed.host, port),
                    parsed.path
                ),
                link: parsed.link,
                host: parsed.host,
                port,
                source: EndpointSource::MinecraftSrv,
            });
        }
    }

    // No SRV. Use the scheme's default port.
    let port = if scheme == "http" { 80 } else { 443 };
    let api = format!(
        "{scheme}://{}{}",
        format_authority(&parsed.host, port),
        parsed.path
    );

    Ok(ServerEndpoint {
        link: parsed.link,
        api,
        host: parsed.host,
        port,
        source: if parsed.scheme.is_some() || parsed.port_explicit {
            EndpointSource::Explicit
        } else {
            EndpointSource::DefaultHttps
        },
    })
}

fn parse_link(input: &str) -> Result<ParsedLink, Error> {
    let raw = input.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err(Error::Address(
            msgs! {
                En: "Server address cannot be empty.",
                Zh: "服务器地址不能为空。"
            }
            .to_string(),
        ));
    }

    if raw.contains("://") {
        let url = Url::parse(raw).map_err(|error| {
            Error::Address(
                msgs! {
                    En: format!("Invalid URL: {error}"),
                    Zh: format!("无效的 URL：{error}")
                }
                .to_string(),
            )
        })?;
        let scheme = url.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(Error::Address(
                msgs! {
                    En: format!("Unsupported scheme `{scheme}`; use http or https"),
                    Zh: format!("不支持的协议 `{scheme}`；请使用 http 或 https")
                }
                .to_string(),
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| {
                Error::Address(
                    msgs! {
                        En: "URL has no host.",
                        Zh: "URL 中没有主机名。"
                    }
                    .to_string(),
                )
            })?
            .trim_matches(['[', ']'])
            .to_string();
        let port = url.port();
        let path = url.path().trim_end_matches('/').to_string();
        return Ok(ParsedLink {
            link: raw.to_string(),
            scheme: Some(scheme),
            host,
            port,
            port_explicit: port.is_some(),
            path,
        });
    }

    let (host, port) = split_host_port(raw)?;
    Ok(ParsedLink {
        link: raw.to_string(),
        scheme: None,
        host,
        port,
        port_explicit: port.is_some(),
        path: String::new(),
    })
}

fn split_host_port(raw: &str) -> Result<(String, Option<u16>), Error> {
    if let Some(rest) = raw.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(Error::Address(
                msgs! {
                    En: "Unterminated IPv6 address.",
                    Zh: "IPv6 地址缺少右括号。"
                }
                .to_string(),
            ));
        };
        let host = &rest[..end];
        host.parse::<std::net::Ipv6Addr>().map_err(|_| {
            Error::Address(
                msgs! {
                    En: "Invalid IPv6 address.",
                    Zh: "无效的 IPv6 地址。"
                }
                .to_string(),
            )
        })?;
        let tail = &rest[end + 1..];
        let port = if tail.is_empty() {
            None
        } else if let Some(value) = tail.strip_prefix(':') {
            Some(parse_port(value)?)
        } else {
            return Err(Error::Address(
                msgs! {
                    En: "Invalid IPv6 address suffix.",
                    Zh: "无效的 IPv6 地址后缀。"
                }
                .to_string(),
            ));
        };
        return Ok((host.to_string(), port));
    }

    let colons = raw.bytes().filter(|byte| *byte == b':').count();
    if colons == 0 {
        if raw.is_empty() {
            return Err(Error::Address(
                msgs! {
                    En: "Server address cannot be empty.",
                    Zh: "服务器地址不能为空。"
                }
                .to_string(),
            ));
        }
        return Ok((raw.to_string(), None));
    }
    if colons > 1 {
        // Bare IPv6 without brackets. It cannot also carry a port.
        raw.parse::<std::net::Ipv6Addr>().map_err(|_| {
            Error::Address(
                msgs! {
                    En: "Invalid server address.",
                    Zh: "无效的服务器地址。"
                }
                .to_string(),
            )
        })?;
        return Ok((raw.to_string(), None));
    }

    let (host, port) = raw.rsplit_once(':').unwrap();
    if host.is_empty() {
        return Err(Error::Address(
            msgs! {
                En: "Server address cannot be empty.",
                Zh: "服务器地址不能为空。"
            }
            .to_string(),
        ));
    }
    Ok((host.to_string(), Some(parse_port(port)?)))
}

fn parse_port(value: &str) -> Result<u16, Error> {
    value.parse::<u16>().map_err(|_| {
        Error::Address(
            msgs! {
                En: format!("Invalid port `{value}`."),
                Zh: format!("无效的端口 `{value}`。")
            }
            .to_string(),
        )
    })
}

async fn lookup_srv_port(service: &str, host: &str) -> Result<Option<u16>, Error> {
    let resolver = match TokioResolver::builder_tokio() {
        Ok(builder) => builder.build(),
        Err(_) => return Ok(None),
    };

    let name = format!("{service}.{host}");
    let lookup = match tokio::time::timeout(SRV_TIMEOUT, resolver.srv_lookup(name)).await {
        Ok(Ok(lookup)) => lookup,
        // NXDOMAIN / timeout / no SRV support: fall through to the next form.
        _ => return Ok(None),
    };

    let mut records: Vec<_> = lookup
        .iter()
        .filter(|record| record.port() > 0 && record.target().to_utf8() != ".")
        .collect();
    records.sort_by_key(|record| (record.priority(), Reverse(record.weight())));
    Ok(records.first().map(|record| record.port()))
}

fn is_ip_or_localhost(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok()
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_urls_and_ports() {
        let parsed = parse_link("https://mc.example.com:23456/yggdrasil/").unwrap();
        assert_eq!(parsed.host, "mc.example.com");
        assert_eq!(parsed.port, Some(23456));
        assert_eq!(parsed.path, "/yggdrasil");

        let parsed = parse_link("mc.example.com:3000").unwrap();
        assert_eq!(parsed.host, "mc.example.com");
        assert_eq!(parsed.port, Some(3000));

        let parsed = parse_link("mc.example.com").unwrap();
        assert_eq!(parsed.host, "mc.example.com");
        assert_eq!(parsed.port, None);
    }

    #[test]
    fn parses_ipv6_addresses() {
        let parsed = parse_link("[::1]:3000").unwrap();
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, Some(3000));

        let parsed = parse_link("http://[2001:db8::1]:8080/").unwrap();
        assert_eq!(parsed.host, "2001:db8::1");
        assert_eq!(parsed.port, Some(8080));
    }

    #[test]
    fn endpoint_uses_original_host_and_resolved_port() {
        let endpoint = ServerEndpoint {
            link: "mc.example.com".into(),
            api: "https://mc.example.com:23456".into(),
            host: "mc.example.com".into(),
            port: 23456,
            source: EndpointSource::MinecraftSrv,
        };
        assert_eq!(endpoint.game_address(), "mc.example.com:23456");
        assert_eq!(
            endpoint.yggdrasil(),
            "https://mc.example.com:23456/yggdrasil"
        );
    }

    #[tokio::test]
    async fn explicit_host_and_port_keeps_http_compatibility() {
        let endpoint = resolve("127.0.0.1:3000").await.unwrap();
        assert_eq!(endpoint.api, "http://127.0.0.1:3000");
        assert_eq!(endpoint.source, EndpointSource::Explicit);

        let endpoint = resolve("https://localhost").await.unwrap();
        assert_eq!(endpoint.api, "https://localhost:443");
    }

    #[test]
    fn formats_ipv6_authority() {
        assert_eq!(format_authority("2001:db8::1", 3000), "[2001:db8::1]:3000");
    }
}
