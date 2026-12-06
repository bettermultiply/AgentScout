use std::io;
use std::net::IpAddr;

use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Version};

pub(super) const MAX_HEADER: usize = 32 * 1024;
pub(super) const MAX_BODY: usize = 8 * 1024 * 1024;

pub(super) fn dns_name(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    (name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        }))
    .then(|| name.to_ascii_lowercase())
}

pub(super) fn host_name(host: &str) -> Option<String> {
    host.parse::<IpAddr>()
        .map(|ip| ip.to_canonical().to_string())
        .ok()
        .or_else(|| dns_name(host))
}

pub(super) fn domain_matches(pattern: &str, host: &str) -> bool {
    if let Some(suffix) = pattern.strip_prefix("*.") {
        dns_name(suffix).is_some_and(|suffix| {
            host.strip_suffix(&suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
        })
    } else {
        host_name(pattern).as_deref() == Some(host)
    }
}

fn authority(value: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(value).ok()?;
    let (host, port) = if let Some(literal) = value.strip_prefix('[') {
        let (name, remainder) = literal.split_once(']')?;
        name.parse::<std::net::Ipv6Addr>().ok()?;
        let port = if remainder.is_empty() {
            None
        } else {
            Some(remainder.strip_prefix(':')?)
        };
        (name, port)
    } else {
        let (name, port) = value
            .split_once(':')
            .map_or((value, None), |(name, port)| (name, Some(port)));
        (name, port)
    };
    if port.is_some_and(|port| port.parse::<u16>().is_err()) {
        return None;
    }
    host_name(host)
}

pub(super) struct Request {
    pub(super) host: String,
    pub(super) authority: HeaderValue,
    pub(super) method: String,
    pub(super) path: String,
}

impl Request {
    pub(super) fn inspect<B>(request: &hyper::Request<B>, tls: bool) -> Option<Self> {
        let headers = request.headers();
        let mut hosts = headers.get_all(header::HOST).iter();
        let host = hosts.next();
        if hosts.next().is_some()
            || request.method() == Method::CONNECT
            || headers.contains_key(header::UPGRADE)
            || headers.contains_key(header::EXPECT)
            || headers.contains_key(header::TRANSFER_ENCODING)
            || connection_fields(headers).any(|field| {
                field.eq_ignore_ascii_case(b"host") || field.eq_ignore_ascii_case(b"upgrade")
            })
        {
            return None;
        }
        let uri = request.uri();
        let field = match request.version() {
            Version::HTTP_11 if uri.authority().is_none() => host?.clone(),
            Version::HTTP_2 if uri.scheme_str() == Some(if tls { "https" } else { "http" }) => {
                HeaderValue::from_str(uri.authority()?.as_str()).ok()?
            }
            _ => return None,
        };
        let name = authority(field.as_bytes())?;
        // A redundant HTTP/2 Host must identify the same authority, including port.
        if request.version() == Version::HTTP_2
            && host.is_some_and(|host| {
                let canonical = |value: &HeaderValue| {
                    let parsed = value
                        .to_str()
                        .ok()?
                        .parse::<hyper::http::uri::Authority>()
                        .ok()?;
                    let default_port = if tls { 443 } else { 80 };
                    Some((
                        authority(value.as_bytes())?,
                        parsed.port_u16().unwrap_or(default_port),
                    ))
                };
                canonical(host) != canonical(&field)
            })
        {
            return None;
        }
        let path = uri.path_and_query()?.as_str();
        if !path.starts_with('/') {
            return None;
        }
        Some(Self {
            host: name,
            authority: field,
            // HTTP methods are case-sensitive; preserve the wire token.
            method: request.method().to_string(),
            path: path.into(),
        })
    }
}

fn connection_fields(headers: &HeaderMap) -> impl Iterator<Item = &[u8]> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .map(<[u8]>::trim_ascii)
}

pub(super) fn strip_hop_headers(headers: &mut HeaderMap) -> io::Result<()> {
    let fields = connection_fields(headers)
        .map(HeaderName::from_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    for name in fields {
        headers.remove(name);
    }
    for name in [
        "connection",
        "proxy-connection",
        "proxy-authorization",
        "proxy-authenticate",
        "keep-alive",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
    Ok(())
}
