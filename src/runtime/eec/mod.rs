mod stdio;
pub use stdio::{ServiceAdapterConfig, StdioAdapter};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, Mutex},
};

#[derive(Debug)]
pub enum AdapterError {
    /// Recoverable version/state conflict (e.g. JSON-RPC -32001); keeps the adapter alive.
    Conflict(String),
    /// Recoverable method-not-found (JSON-RPC -32601); keeps the adapter alive.
    Unsupported(String),
    /// Fatal transport, protocol, or unrecoverable adapter failure.
    Fatal(io::Error),
}

impl AdapterError {
    pub fn into_io(self) -> io::Error {
        match self {
            Self::Conflict(message) => io::Error::other(message),
            Self::Unsupported(message) => io::Error::new(io::ErrorKind::Unsupported, message),
            Self::Fatal(error) => error,
        }
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(message) | Self::Unsupported(message) => f.write_str(message),
            Self::Fatal(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for AdapterError {}

impl From<io::Error> for AdapterError {
    fn from(error: io::Error) -> Self {
        Self::Fatal(error)
    }
}

fn default_mutated() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ObserveResult {
    #[serde(default = "default_mutated")]
    pub mutated: bool,
}

impl Default for ObserveResult {
    fn default() -> Self {
        Self { mutated: true }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Description {
    pub tools: Vec<String>,
    pub network: Vec<NetworkRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkRule {
    pub domain: String,
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub read_only: bool,
}

pub trait ServiceAdapter: Send {
    fn describe(&mut self) -> io::Result<Description>;
    fn fork(&mut self, parent: Option<&str>, child: &str) -> io::Result<()>;
    fn simulate(&mut self, state: &str, op_id: &str, invocation: &Invocation) -> io::Result<Value>;
    fn commit(&mut self, state: &str) -> Result<Vec<String>, AdapterError>;
    fn discard(&mut self, state: &str) -> io::Result<()>;
    fn observe(
        &mut self,
        _op_id: &str,
        _invocation: &Invocation,
        _result: &Value,
    ) -> Result<ObserveResult, AdapterError> {
        Err(AdapterError::Unsupported(
            "Service Adapter does not support observe".into(),
        ))
    }
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Invocation {
    Tool {
        action_id: String,
        tool: String,
        arguments: Value,
    },
    Http {
        scheme: &'static str,
        host: String,
        port: u16,
        #[serde(skip)]
        target_ip: std::net::IpAddr,
        method: String,
        path: String,
        headers: Vec<(String, Vec<u8>)>,
        body: Vec<u8>,
    },
}

#[derive(Clone, Serialize)]
pub struct Simulation {
    pub adapter_id: Arc<str>,
    pub op_id: String,
    pub result: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

struct Entry {
    id: Arc<str>,
    description: Description,
    adapter: Box<dyn ServiceAdapter>,
    authority_epoch: u64,
    diverged: bool,
}

#[derive(Clone)]
struct Recorded {
    adapter: usize,
    invocation: Arc<Invocation>,
    response: Simulation,
}

struct Branch {
    id: String,
    base_epochs: Vec<u64>,
    touched: Vec<usize>,
    ops: Vec<Recorded>,
    // Only the immediately preceding identical invocation can be reused. Do not
    // infer purity from HTTP methods or restore cache entries after an error.
    cached_read: bool,
    publication: Publication,
}

#[derive(Default)]
enum Publication {
    #[default]
    Open,
    Releasing {
        plans: Vec<usize>,
        ops: std::collections::VecDeque<usize>,
        report: CommitReport,
        pending: Option<String>,
    },
    Finished(CommitReport),
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CommitReport {
    pub committed_ops: Vec<String>,
    pub failed_op: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum CommitProgress {
    Continue,
    Replay {
        op_id: String,
        tool: String,
        arguments: Value,
    },
    Finished {
        report: CommitReport,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReplayReceipt {
    pub op_id: String,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct Coordinator(Mutex<Registry>);

#[derive(Default)]
struct Registry {
    adapters: Vec<Entry>,
    branches: HashMap<String, Branch>,
    sequence: u64,
}

impl Coordinator {
    pub fn register(&self, id: String, mut adapter: Box<dyn ServiceAdapter>) -> io::Result<()> {
        let description = adapter.describe()?;
        let mut registry = self.0.lock().unwrap();
        if id.is_empty()
            || registry
                .adapters
                .iter()
                .any(|entry| entry.id.as_ref() == id)
            || !registry.branches.is_empty()
        {
            return Err(io::Error::other(
                "invalid or late Service Adapter registration",
            ));
        }
        registry.adapters.push(Entry {
            id: id.into(),
            description,
            adapter,
            authority_epoch: 0,
            diverged: false,
        });
        Ok(())
    }

    pub fn available(&self) -> bool {
        !self.0.lock().unwrap().adapters.is_empty()
    }

    pub fn matches_host(&self, host: &str) -> bool {
        self.0.lock().unwrap().adapters.iter().any(|entry| {
            entry
                .description
                .network
                .iter()
                .any(|rule| domain_matches(&rule.domain, host))
        })
    }

    pub fn matches_network(&self, host: &str, method: &str, path: &str) -> bool {
        self.0.lock().unwrap().adapters.iter().any(|entry| {
            entry
                .description
                .network
                .iter()
                .any(|rule| rule.matches(host, method, path))
        })
    }

    pub fn fork(&self, parent: Option<&str>, env: &str) -> io::Result<()> {
        let mut registry = self.0.lock().unwrap();
        let Registry {
            branches,
            adapters,
            sequence,
        } = &mut *registry;
        if adapters.is_empty() {
            return Ok(());
        }
        let source = parent
            .map(|parent| branches.get(parent).ok_or_else(unknown))
            .transpose()?;
        if source.is_some_and(|branch| matches!(branch.publication, Publication::Releasing { .. }))
        {
            return Err(io::Error::other("effect publication in progress"));
        }
        let inherited = source.filter(|branch| matches!(branch.publication, Publication::Open));
        *sequence += 1;
        let id = format!("state-{sequence}");
        let mut base_epochs = Vec::with_capacity(adapters.len());
        for index in 0..adapters.len() {
            // Only inherit an open parent's branch state for adapters it actually simulated on.
            // Untouched (e.g. authority) or already-committed parents fork from the current
            // synchronized authority baseline so observed mutations are always visible.
            let parent_branch = inherited.filter(|branch| branch.touched.contains(&index));
            if let Err(error) = adapters[index]
                .adapter
                .fork(parent_branch.map(|branch| branch.id.as_str()), &id)
            {
                for entry in &mut adapters[..=index] {
                    let _ = entry.adapter.discard(&id);
                }
                return Err(error);
            }
            base_epochs.push(parent_branch.map_or(adapters[index].authority_epoch, |branch| {
                branch.base_epochs.get(index).copied().unwrap_or(0)
            }));
        }
        branches.insert(
            env.into(),
            Branch {
                id,
                base_epochs,
                touched: inherited.map_or_else(Vec::new, |b| b.touched.clone()),
                ops: inherited.map_or_else(Vec::new, |b| b.ops.clone()),
                cached_read: inherited.is_some_and(|b| b.cached_read),
                publication: Publication::Open,
            },
        );
        Ok(())
    }

    pub fn observe(&self, invocation: Invocation, result: Value) -> io::Result<()> {
        let mut registry = self.0.lock().unwrap();
        let Some(index) = registry.matching_adapter(&invocation) else {
            return Ok(());
        };
        registry.sequence += 1;
        let op_id = format!("obs-{}", registry.sequence);
        let entry = &mut registry.adapters[index];
        if entry.diverged {
            return Ok(());
        }
        match entry.adapter.observe(&op_id, &invocation, &result) {
            Ok(outcome) => {
                if outcome.mutated {
                    entry.authority_epoch += 1;
                }
                Ok(())
            }
            Err(AdapterError::Unsupported(reason)) => {
                entry.diverged = true;
                tracing::warn!(
                    adapter = %entry.id,
                    %reason,
                    "Service Adapter does not support observe; marking authority state diverged"
                );
                Ok(())
            }
            Err(AdapterError::Conflict(reason)) => {
                entry.diverged = true;
                tracing::warn!(
                    adapter = %entry.id,
                    %reason,
                    "Service Adapter observe conflict; marking authority state diverged"
                );
                Ok(())
            }
            Err(AdapterError::Fatal(error)) => {
                entry.diverged = true;
                Err(error)
            }
        }
    }

    pub(crate) fn can_replace(&self, target: &str) -> bool {
        self.0.lock().unwrap().branches.get(target).is_none_or(|branch| match &branch.publication {
            Publication::Open => true,
            Publication::Releasing { .. } => false,
            Publication::Finished(report) => report.committed_ops.is_empty() && report.error.is_none(),
        })
    }

    pub fn accept(&self, source: &str, target: &str) {
        if source == target {
            return;
        }
        let mut registry = self.0.lock().unwrap();
        if let Some(winner) = registry.branches.remove(source) {
            if let Some(previous) = registry.branches.insert(target.into(), winner) {
                registry.discard_state(&previous.id);
            }
        }
    }

    pub fn discard(&self, env: &str) {
        let mut registry = self.0.lock().unwrap();
        if let Some(branch) = registry.branches.remove(env) {
            registry.discard_state(&branch.id);
        }
    }

    pub fn shutdown(&self) {
        *self.0.lock().unwrap() = Registry::default();
    }

    pub fn simulate(&self, env: &str, invocation: Invocation) -> io::Result<Simulation> {
        let mut registry = self.0.lock().unwrap();
        let index = registry
            .matching_adapter(&invocation)
            .ok_or_else(|| io::Error::other("no matching Service Adapter"))?;
        let Registry {
            branches,
            adapters,
            sequence,
        } = &mut *registry;
        if adapters[index].diverged {
            return Err(io::Error::other(format!(
                "{}: authority state diverged; simulation refused",
                adapters[index].id
            )));
        }
        let branch = branches.get_mut(env).ok_or_else(unknown)?;
        if !matches!(branch.publication, Publication::Open) {
            return Err(io::Error::other("effect state is sealed"));
        }
        if let Invocation::Tool { action_id, .. } = &invocation {
            if let Some(op) = branch.ops.iter().rev().find(|op| matches!(op.invocation.as_ref(), Invocation::Tool { action_id: id, .. } if id == action_id)) {
                return if *op.invocation == invocation { Ok(op.response.clone()) }
                    else { Err(io::Error::other("conflicting simulated action identity")) };
            }
        }
        let read = match &invocation {
            Invocation::Http {
                host, method, path, ..
            } if method == "GET" || method == "HEAD" => adapters[index]
                .description
                .network
                .iter()
                .find(|rule| rule.matches(host, method, path))
                .is_some_and(|rule| rule.read_only),
            _ => false,
        };
        if read
            && branch.cached_read
            && let Some(op) = branch.ops.last()
            && *op.invocation == invocation
        {
            return Ok(op.response.clone());
        }
        branch.cached_read = false;
        *sequence += 1;
        let op_id = format!("op-{sequence}");
        let entry = &mut adapters[index];
        if !branch.touched.contains(&index) {
            branch.touched.push(index);
        }
        let result = entry.adapter.simulate(&branch.id, &op_id, &invocation)?;
        if matches!(invocation, Invocation::Http { .. }) {
            validate_http(&result)?;
        }
        let response = Simulation {
            adapter_id: entry.id.clone(),
            op_id,
            result,
        };
        branch.ops.push(Recorded {
            adapter: index,
            invocation: Arc::new(invocation),
            response: response.clone(),
        });
        branch.cached_read = read;
        Ok(response)
    }

    pub fn commit(&self, env: &str, receipt: Option<ReplayReceipt>) -> io::Result<CommitProgress> {
        let mut registry = self.0.lock().unwrap();
        let Registry {
            branches, adapters, ..
        } = &mut *registry;
        let Some(branch) = branches.get_mut(env) else {
            return if adapters.is_empty() {
                Ok(CommitProgress::Finished {
                    report: CommitReport::default(),
                })
            } else {
                Err(unknown())
            };
        };
        branch.commit(adapters, receipt)
    }
}

impl Branch {
    fn commit(
        &mut self,
        adapters: &mut [Entry],
        receipt: Option<ReplayReceipt>,
    ) -> io::Result<CommitProgress> {
        if let Publication::Finished(report) = &self.publication {
            return Ok(CommitProgress::Finished {
                report: report.clone(),
            });
        }
        if matches!(self.publication, Publication::Open) && receipt.is_none() {
            self.publication = Publication::Releasing {
                plans: self.touched.iter().rev().copied().collect(),
                ops: Default::default(),
                report: Default::default(),
                pending: None,
            };
        }
        let Publication::Releasing {
            plans,
            ops,
            report,
            pending,
        } = &mut self.publication
        else {
            return Err(io::Error::other("unexpected release receipt"));
        };
        match (pending.as_ref(), receipt) {
            (Some(id), Some(receipt)) if *id == receipt.op_id => {
                *pending = None;
                if let Some(error) = receipt.error {
                    report.failed_op = Some(receipt.op_id);
                    report.error = Some(error);
                } else {
                    report.committed_ops.push(receipt.op_id);
                }
            }
            (None, None) => {}
            _ => {
                return Err(io::Error::other(
                    "release receipt does not match pending operation",
                ));
            }
        }
        while report.error.is_none() {
            if let Some(index) = ops.pop_front() {
                let op = &self.ops[index];
                let op_id = op.response.op_id.clone();
                match op.invocation.as_ref() {
                    Invocation::Tool {
                        tool, arguments, ..
                    } => {
                        *pending = Some(op_id.clone());
                        return Ok(CommitProgress::Replay {
                            op_id,
                            tool: tool.clone(),
                            arguments: arguments.clone(),
                        });
                    }
                    invocation => match release_http(invocation) {
                        Ok(()) => {
                            report.committed_ops.push(op_id);
                            return Ok(CommitProgress::Continue);
                        }
                        Err(error) => {
                            report.failed_op = Some(op_id);
                            report.error = Some(error.to_string());
                        }
                    },
                }
            } else if let Some(index) = plans.pop() {
                let entry = &mut adapters[index];
                if entry.diverged {
                    report.error = Some(format!(
                        "{}: authority state diverged; commit refused",
                        entry.id
                    ));
                    continue;
                }
                let base_epoch = self.base_epochs.get(index).copied().unwrap_or(0);
                if base_epoch != entry.authority_epoch {
                    report.error = Some(format!(
                        "{}: conflict: branch forked at authority epoch {base_epoch}, current epoch is {}",
                        entry.id, entry.authority_epoch
                    ));
                    continue;
                }
                let plan = match entry.adapter.commit(&self.id) {
                    Ok(ids) => {
                        let mut seen = std::collections::HashSet::new();
                        let resolved = ids
                            .into_iter()
                            .map(|id| {
                                self.ops
                                    .iter()
                                    .position(|op| op.adapter == index && op.response.op_id == id)
                                    .filter(|op| seen.insert(*op))
                                    .ok_or_else(|| io::Error::other("invalid commit operation list"))
                            })
                            .collect::<io::Result<std::collections::VecDeque<_>>>();
                        if let Ok(ref plan) = resolved
                            && !plan.is_empty()
                        {
                            entry.authority_epoch += 1;
                        }
                        resolved.map_err(|error| error.to_string())
                    }
                    Err(error) => Err(error.to_string()),
                };
                match plan {
                    Ok(plan) => *ops = plan,
                    Err(error) => report.error = Some(format!("{}: {error}", entry.id)),
                }
            } else {
                break;
            }
        }
        let report = report.clone();
        self.ops.clear();
        self.publication = Publication::Finished(report.clone());
        Ok(CommitProgress::Finished { report })
    }
}

impl Registry {
    fn matching_adapter(&self, invocation: &Invocation) -> Option<usize> {
        self.adapters.iter().position(|entry| match invocation {
            Invocation::Tool { tool, .. } => entry.description.tools.contains(tool),
            Invocation::Http {
                host, method, path, ..
            } => entry
                .description
                .network
                .iter()
                .any(|rule| rule.matches(host, method, path)),
        })
    }

    fn discard_state(&mut self, id: &str) {
        for entry in &mut self.adapters {
            if let Err(error) = entry.adapter.discard(id) {
                tracing::warn!(adapter = %entry.id, %error, "Service Adapter discard failed");
            }
        }
    }
}

impl NetworkRule {
    fn matches(&self, host: &str, method: &str, path: &str) -> bool {
        domain_matches(&self.domain, host)
            && self.method == method
            && self.path == path.split('?').next().unwrap_or(path)
    }
}

fn domain_matches(domain: &str, host: &str) -> bool {
    domain == host
        || domain.strip_prefix("*.").is_some_and(|suffix| {
            host.strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
        })
}

fn unknown() -> io::Error {
    io::Error::other("unknown effect Environment")
}

fn validate_http(value: &Value) -> io::Result<()> {
    let result: HttpResponse = serde_json::from_value(value.clone()).map_err(io::Error::other)?;
    if !(200..=599).contains(&result.status) || result.body.len() > 8 * 1024 * 1024 {
        return Err(io::Error::other("invalid simulated HTTP status or body"));
    }
    for (name, value) in result.headers {
        hyper::header::HeaderName::from_bytes(name.as_bytes()).map_err(io::Error::other)?;
        hyper::header::HeaderValue::from_str(&value).map_err(io::Error::other)?;
    }
    Ok(())
}

fn release_http(invocation: &Invocation) -> io::Result<()> {
    let Invocation::Http {
        scheme,
        host,
        port,
        target_ip,
        method,
        path,
        headers,
        body,
    } = invocation
    else {
        unreachable!()
    };
    let destination = std::net::SocketAddr::new(*target_ip, *port);
    if let Ok(literal) = host.parse::<std::net::IpAddr>()
        && literal != *target_ip
    {
        return Err(io::Error::other(
            "HTTP authority does not match original destination",
        ));
    }
    let client = reqwest::blocking::Client::builder()
        .resolve(host, destination)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|_| io::Error::other("HTTP release client unavailable"))?;
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(io::Error::other)?;
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut request = client
        .request(method, format!("{scheme}://{authority}{path}"))
        .body(body.clone());
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_slice());
    }
    let response = request
        .send()
        .map_err(|_| io::Error::other("HTTP release transport failed"))?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "HTTP release returned {}",
            response.status()
        )));
    }
    Ok(())
}

fn adapter_invocation(invocation: &Invocation) -> Value {
    let mut value = json!(invocation);
    if let Invocation::Http { headers, .. } = invocation {
        value["headers"] = json!(
            headers
                .iter()
                .filter(|(name, _)| !matches!(
                    name.as_str(),
                    "authorization" | "proxy-authorization" | "cookie"
                ))
                .collect::<Vec<_>>()
        );
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_rejects_published_or_uncertain_effects() {
        let coordinator = Coordinator::default();
        for (publication, allowed) in [
            (Publication::Open, true),
            (Publication::Finished(CommitReport::default()), true),
            (Publication::Finished(CommitReport { committed_ops: vec!["released".into()], ..Default::default() }), false),
            (Publication::Finished(CommitReport { error: Some("uncertain release".into()), ..Default::default() }), false),
            (Publication::Releasing { plans: vec![], ops: Default::default(), report: Default::default(), pending: None }, false),
        ] {
            coordinator.0.lock().unwrap().branches.insert("target".into(), Branch {
                id: "state".into(), base_epochs: vec![], touched: vec![], ops: vec![], cached_read: false, publication,
            });
            assert_eq!(coordinator.can_replace("target"), allowed);
        }
    }

    struct MockAdapter {
        supports_observe: bool,
        authority_val: i64,
        authority_version: u64,
        branches: HashMap<String, (i64, u64, Vec<String>)>,
        force_conflict_once: bool,
    }

    impl MockAdapter {
        fn new(supports_observe: bool) -> Self {
            Self {
                supports_observe,
                authority_val: 0,
                authority_version: 0,
                branches: HashMap::new(),
                force_conflict_once: false,
            }
        }
    }

    impl ServiceAdapter for MockAdapter {
        fn describe(&mut self) -> io::Result<Description> {
            Ok(Description {
                tools: vec!["get_val".into(), "set_val".into()],
                network: vec![],
            })
        }
        fn fork(&mut self, parent: Option<&str>, child: &str) -> io::Result<()> {
            let entry = match parent {
                None => (self.authority_val, self.authority_version, vec![]),
                Some(id) => self.branches.get(id).cloned().ok_or_else(|| io::Error::other("unknown parent"))?,
            };
            self.branches.insert(child.into(), entry);
            Ok(())
        }
        fn simulate(&mut self, state: &str, op_id: &str, invocation: &Invocation) -> io::Result<Value> {
            let (val, _, ops) = self.branches.get_mut(state).ok_or_else(|| io::Error::other("unknown state"))?;
            let Invocation::Tool { tool, arguments, .. } = invocation else {
                return Err(io::Error::other("unexpected http"));
            };
            if tool == "set_val" {
                *val = arguments["v"].as_i64().unwrap_or(0);
                ops.push(op_id.into());
            }
            Ok(json!({"val": *val}))
        }
        fn commit(&mut self, state: &str) -> Result<Vec<String>, AdapterError> {
            if self.force_conflict_once {
                self.force_conflict_once = false;
                return Err(AdapterError::Conflict("injected conflict".into()));
            }
            let (val, base_ver, ops) = self.branches.get(state).cloned().ok_or_else(|| AdapterError::Fatal(io::Error::other("unknown state")))?;
            if base_ver != self.authority_version {
                return Err(AdapterError::Conflict("stale base_version".into()));
            }
            if !ops.is_empty() {
                self.authority_val = val;
                self.authority_version += 1;
            }
            Ok(ops)
        }
        fn discard(&mut self, state: &str) -> io::Result<()> {
            self.branches.remove(state);
            Ok(())
        }
        fn observe(&mut self, _op_id: &str, invocation: &Invocation, _result: &Value) -> Result<ObserveResult, AdapterError> {
            if !self.supports_observe {
                return Err(AdapterError::Unsupported("method not found".into()));
            }
            let Invocation::Tool { tool, arguments, .. } = invocation else {
                return Ok(ObserveResult { mutated: false });
            };
            if tool == "set_val" {
                self.authority_val = arguments["v"].as_i64().unwrap_or(0);
                self.authority_version += 1;
                return Ok(ObserveResult { mutated: true });
            }
            Ok(ObserveResult { mutated: false })
        }
    }

    #[test]
    fn observe_syncs_authority_conflicts_stale_and_preserves_adapter() {
        let coordinator = Coordinator::default();
        coordinator.register("mock".into(), Box::new(MockAdapter::new(true))).unwrap();
        coordinator.fork(None, "auth").unwrap();
        coordinator.fork(Some("auth"), "stale").unwrap();

        // Stale branch simulates before authority mutates.
        let sim = coordinator.simulate("stale", Invocation::Tool {
            action_id: "a1".into(), tool: "set_val".into(), arguments: json!({"v": 10}),
        }).unwrap();
        assert_eq!(sim.result["val"], json!(10));

        // Unrelated tool is a no-op; read-only observe does not bump epoch.
        coordinator.observe(Invocation::Tool {
            action_id: "r0".into(), tool: "bash".into(), arguments: json!({}),
        }, json!({})).unwrap();
        coordinator.observe(Invocation::Tool {
            action_id: "r1".into(), tool: "get_val".into(), arguments: json!({}),
        }, json!({"val": 0})).unwrap();

        // Authority mutates directly -> observe updates baseline and bumps epoch.
        coordinator.observe(Invocation::Tool {
            action_id: "w1".into(), tool: "set_val".into(), arguments: json!({"v": 42}),
        }, json!({"val": 42})).unwrap();

        // Stale branch fails commit with conflict report (without killing adapter).
        let CommitProgress::Finished { report } = coordinator.commit("stale", None).unwrap() else {
            panic!("expected conflict Finished report");
        };
        assert!(report.error.as_deref().is_some_and(|e| e.contains("conflict")));

        // Fresh branch forked from untouched authority sees updated state (42) and commits cleanly!
        coordinator.fork(Some("auth"), "fresh").unwrap();
        let read = coordinator.simulate("fresh", Invocation::Tool {
            action_id: "a2".into(), tool: "get_val".into(), arguments: json!({}),
        }).unwrap();
        assert_eq!(read.result["val"], json!(42));
        let write = coordinator.simulate("fresh", Invocation::Tool {
            action_id: "a3".into(), tool: "set_val".into(), arguments: json!({"v": 99}),
        }).unwrap();
        let CommitProgress::Replay { op_id, .. } = coordinator.commit("fresh", None).unwrap() else {
            panic!("expected Replay for fresh branch");
        };
        assert_eq!(op_id, write.op_id);
        let CommitProgress::Finished { report } = coordinator.commit(
            "fresh",
            Some(ReplayReceipt { op_id: op_id.clone(), error: None }),
        ).unwrap() else {
            panic!("expected Finished after replay");
        };
        assert_eq!(report.error, None);
        assert_eq!(report.committed_ops, vec![op_id]);
    }

    #[test]
    fn unsupported_observe_fails_closed_on_simulate_and_commit() {
        let coordinator = Coordinator::default();
        coordinator.register("legacy".into(), Box::new(MockAdapter::new(false))).unwrap();
        coordinator.fork(None, "cand").unwrap();
        coordinator.simulate("cand", Invocation::Tool {
            action_id: "a1".into(), tool: "set_val".into(), arguments: json!({"v": 1}),
        }).unwrap();

        // Observing a matching tool on an adapter without observe marks it diverged.
        coordinator.observe(Invocation::Tool {
            action_id: "w1".into(), tool: "set_val".into(), arguments: json!({"v": 2}),
        }, json!({})).unwrap();

        // Subsequent simulate and commit are both refused fail-closed.
        assert!(coordinator.simulate("cand", Invocation::Tool {
            action_id: "a2".into(), tool: "get_val".into(), arguments: json!({}),
        }).is_err());
        let CommitProgress::Finished { report } = coordinator.commit("cand", None).unwrap() else {
            panic!("expected diverged commit refusal");
        };
        assert!(report.error.as_deref().is_some_and(|e| e.contains("diverged")));
    }

    #[test]
    fn adapter_conflict_error_rejects_commit_without_killing_adapter() {
        let mut adapter = MockAdapter::new(true);
        adapter.force_conflict_once = true;
        let coordinator = Coordinator::default();
        coordinator.register("mock".into(), Box::new(adapter)).unwrap();
        coordinator.fork(None, "b1").unwrap();
        coordinator.simulate("b1", Invocation::Tool {
            action_id: "a1".into(), tool: "set_val".into(), arguments: json!({"v": 7}),
        }).unwrap();

        let CommitProgress::Finished { report } = coordinator.commit("b1", None).unwrap() else {
            panic!("expected conflict Finished report");
        };
        assert!(report.error.as_deref().is_some_and(|e| e.contains("injected conflict")));

        // Adapter remains usable for subsequent branches.
        coordinator.fork(None, "b2").unwrap();
        let sim = coordinator.simulate("b2", Invocation::Tool {
            action_id: "a2".into(), tool: "get_val".into(), arguments: json!({}),
        }).unwrap();
        assert_eq!(sim.result["val"], json!(0));
    }
}
