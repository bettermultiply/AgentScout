use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::time::Instant;

const MAX_HEADER: usize = 32 * 1024;
const MAX_BODY: usize = 8 * 1024 * 1024;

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
    pub(super) method: String,
    pub(super) path: String,
    headers: Vec<(String, Vec<u8>)>,
    pub(super) body: Vec<u8>,
    content_length: usize,
}

pub(super) enum Inspection {
    Request(Request),
    Unsupported,
    Unknown,
}

impl Request {
    pub(super) fn read_head(
        reader: &mut impl Read,
        bytes: &mut Vec<u8>,
        deadline: Instant,
    ) -> Inspection {
        let mut buf = [0; 4096];
        loop {
            let mut headers = [httparse::EMPTY_HEADER; 96];
            let mut request = httparse::Request::new(&mut headers);
            match request.parse(bytes) {
                Ok(httparse::Status::Complete(offset)) => {
                    return Self::parsed(request, &bytes[offset..]);
                }
                Err(_) => return Inspection::Unknown,
                Ok(httparse::Status::Partial) => (),
            }
            if bytes.len() >= MAX_HEADER || Instant::now() >= deadline {
                return Inspection::Unknown;
            }
            let limit = buf.len().min(MAX_HEADER - bytes.len());
            match reader.read(&mut buf[..limit]) {
                Ok(0) | Err(_) => return Inspection::Unknown,
                Ok(count) => bytes.extend_from_slice(&buf[..count]),
            }
        }
    }

    fn parsed(request: httparse::Request<'_, '_>, body: &[u8]) -> Inspection {
        let field = |name: &'static str| {
            request
                .headers
                .iter()
                .filter(move |header| header.name.eq_ignore_ascii_case(name))
        };
        let Some(method) = request.method else {
            return Inspection::Unknown;
        };
        if method.eq_ignore_ascii_case("CONNECT")
            || field("upgrade").next().is_some()
            || field("connection").any(|header| {
                header
                    .value
                    .split(|byte| *byte == b',')
                    .any(|part| part.trim_ascii().eq_ignore_ascii_case(b"upgrade"))
            })
            || field("transfer-encoding").next().is_some()
            || field("expect").next().is_some()
        {
            return Inspection::Unsupported;
        }
        let Some(path) = request.path.filter(|path| path.starts_with('/')) else {
            return Inspection::Unsupported;
        };
        let mut hosts = field("host");
        let Some(host) = hosts.next().and_then(|header| authority(header.value)) else {
            return Inspection::Unknown;
        };
        let mut lengths = field("content-length");
        let length = lengths.next().map_or(Some(0), |header| {
            std::str::from_utf8(header.value)
                .ok()?
                .parse::<usize>()
                .ok()
        });
        let Some(content_length) = length.filter(|length| *length <= MAX_BODY) else {
            return Inspection::Unsupported;
        };
        if request.version != Some(1) || hosts.next().is_some() || lengths.next().is_some() {
            return Inspection::Unsupported;
        }
        let hop_by_hop: Vec<_> = field("connection")
            .flat_map(|header| header.value.split(|byte| *byte == b','))
            .map(<[u8]>::trim_ascii)
            .collect();
        let headers = request
            .headers
            .iter()
            .filter(|header| {
                ![
                    "connection",
                    "proxy-connection",
                    "proxy-authorization",
                    "keep-alive",
                    "te",
                    "trailer",
                    "content-length",
                ]
                .iter()
                .any(|name| header.name.eq_ignore_ascii_case(name))
                    && !hop_by_hop
                        .iter()
                        .any(|name| header.name.as_bytes().eq_ignore_ascii_case(name))
            })
            .map(|header| (header.name.to_owned(), header.value.to_vec()))
            .collect();
        // Host is required upstream even if a caller lists it as hop-by-hop.
        if hop_by_hop
            .iter()
            .any(|name| name.eq_ignore_ascii_case(b"host"))
        {
            return Inspection::Unsupported;
        }
        Inspection::Request(Self {
            host,
            method: method.into(),
            path: path.into(),
            headers,
            body: body[..content_length.min(body.len())].to_vec(),
            content_length,
        })
    }

    pub(super) fn read_body(
        &mut self,
        reader: &mut impl Read,
        deadline: Instant,
    ) -> io::Result<()> {
        let mut buf = [0; 8192];
        while self.body.len() < self.content_length {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP request body timed out",
                ));
            }
            let limit = buf.len().min(self.content_length - self.body.len());
            let count = reader.read(&mut buf[..limit])?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete HTTP body",
                ));
            }
            self.body.extend_from_slice(&buf[..count]);
        }
        Ok(())
    }

    pub(super) fn write(&self, writer: &mut impl Write) -> io::Result<()> {
        let mut out = Vec::new();
        write!(out, "{} {} HTTP/1.1\r\n", self.method, self.path)?;
        for (name, value) in &self.headers {
            write!(out, "{name}: ")?;
            out.write_all(value)?;
            out.write_all(b"\r\n")?;
        }
        write!(
            out,
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.body.len()
        )?;
        writer.write_all(&out)?;
        writer.write_all(&self.body)?;
        writer.flush()
    }
}
