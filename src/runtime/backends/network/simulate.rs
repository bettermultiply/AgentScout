use std::io::{self, Write};
use std::sync::Arc;

use super::http::{Request, dns_name, domain_matches, host_name};

pub struct NetRequest<'a> {
    pub host: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
}

pub struct SimulatedResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl SimulatedResponse {
    pub(super) fn write(self, output: &mut impl Write) -> io::Result<()> {
        if !(200..=599).contains(&self.status) {
            return Err(io::Error::other("invalid simulated HTTP status"));
        }
        write!(
            output,
            "HTTP/1.1 {} Simulated\r\nX-AScout-Source: simulator\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            self.body.len()
        )?;
        output.write_all(&self.body)?;
        output.flush()
    }
}

pub trait NetSimulator: Send + Sync {
    fn simulate(&self, request: NetRequest<'_>) -> io::Result<SimulatedResponse>;
}

#[derive(Clone, Default)]
pub struct SimulatableRegistry {
    entries: Vec<Entry>,
}

#[derive(Clone)]
struct Entry {
    domain: String,
    method: String,
    path: String,
    simulator: Arc<dyn NetSimulator>,
}

impl SimulatableRegistry {
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.entries.iter().map(|entry| {
            (
                entry.domain.as_str(),
                entry.method.as_str(),
                entry.path.as_str(),
            )
        })
    }

    pub fn register(
        &mut self,
        domain: &str,
        method: &str,
        path: &str,
        simulator: Arc<dyn NetSimulator>,
    ) -> io::Result<()> {
        let domain = if let Some(suffix) = domain.strip_prefix("*.") {
            dns_name(suffix).map(|name| format!("*.{name}"))
        } else {
            host_name(domain)
        }
        .ok_or_else(|| io::Error::other("invalid simulator domain"))?;
        if !path.starts_with('/')
            || path
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == b' ')
            || method.is_empty()
            || !method
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte == b'-')
        {
            return Err(io::Error::other("invalid simulator method or path prefix"));
        }
        let overlaps = |left: &str, right: &str| {
            left == right
                || domain_matches(left, right)
                || domain_matches(right, left)
                || match (left.strip_prefix("*."), right.strip_prefix("*.")) {
                    (Some(left_suffix), Some(right_suffix)) => {
                        domain_matches(left, right_suffix) || domain_matches(right, left_suffix)
                    }
                    _ => false,
                }
        };
        if self.entries.iter().any(|entry| {
            entry.method == method
                && (entry.path.starts_with(path) || path.starts_with(&entry.path))
                && overlaps(&entry.domain, &domain)
        }) {
            return Err(io::Error::other("overlapping simulator registration"));
        }
        self.entries.push(Entry {
            domain,
            method: method.into(),
            path: path.into(),
            simulator,
        });
        Ok(())
    }

    pub(super) fn matches_host(&self, host: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| domain_matches(&entry.domain, host))
    }

    pub(super) fn find(&self, request: &Request) -> Option<&dyn NetSimulator> {
        self.entries
            .iter()
            .find(|entry| {
                entry.method == request.method
                    && domain_matches(&entry.domain, &request.host)
                    && request.path.starts_with(&entry.path)
            })
            .map(|entry| entry.simulator.as_ref())
    }
}
