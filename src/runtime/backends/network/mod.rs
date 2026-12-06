mod http;
mod kernel;
mod proxy;
mod simulate;
mod tls;

pub use simulate::{NetRequest, NetSimulator, SimulatableRegistry, SimulatedResponse};

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::{Semaphore, oneshot, watch};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::contract::{
    DomainEffect, EffectMode, EventPayload, ExecutionIdentity, RuntimeCapabilities,
};

pub type NetSignalSink = Arc<dyn Fn(String, EventPayload) + Send + Sync>;
use crate::runtime::backends::filesystem::intercept::lsm::Lsm;
use crate::runtime::execution_wire::Message;
use crate::runtime::process::{ProcessCgroupManager, cgroup};
use kernel::Maps;

const MAX_CONNECTIONS: usize = 128;
const MAX_ACCESSES: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    resolvers: Vec<IpAddr>,
    #[serde(skip)]
    pub simulators: SimulatableRegistry,
}

pub(crate) struct Interceptor {
    _hooks: Mutex<Lsm>,
    maps: Maps,
    state: Arc<Mutex<State>>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    ca: Arc<tls::Ca>,
    registry: Arc<SimulatableRegistry>,
}

#[derive(Default)]
struct State {
    environments: HashMap<String, Environment>,
    commands: HashMap<u64, Command>,
    connections: HashMap<u64, Connection>,
    sequence: u64,
    sink: Option<NetSignalSink>,
}

struct Environment {
    holder: u64,
    background: u64,
    epoch: u64,
    rules: DomainEffect,
}

struct Command {
    environment: String,
    identity: Option<ExecutionIdentity>,
    cmd_id: u64,
    first: bool,
    path: PathBuf,
    terminal: Option<(EffectMode, Value)>,
    accesses: BTreeMap<(String, u16, Option<String>, bool), Value>,
    truncated: bool,
}

struct Connection {
    environment: String,
    command: Option<u64>,
    cancellation: watch::Sender<bool>,
}

impl Connection {
    fn close(&mut self) {
        self.cancellation.send_replace(true);
    }
}

impl Command {
    fn record(&mut self, host: &str, port: u16, method: Option<&str>, simulated: bool) {
        let key = (host.to_owned(), port, method.map(str::to_owned), simulated);
        if self.accesses.len() < MAX_ACCESSES {
            self.accesses.entry(key).or_insert_with(
                || json!({"host":host,"port":port,"method":method,"simulated":simulated}),
            );
        } else if !self.accesses.contains_key(&key) {
            self.truncated = true;
        }
    }

    fn observe(&mut self, sink: Option<&NetSignalSink>, epoch: u64) {
        if !self.first {
            self.first = true;
            if let (Some(sink), Some(identity)) = (sink, &self.identity) {
                sink(
                    self.environment.clone(),
                    EventPayload::FirstNetAccess {
                        identity: identity.clone(),
                        cmd_id: self.cmd_id,
                        rule_epoch: epoch,
                    },
                );
            }
        }
    }

    fn terminate(
        &mut self,
        sink: Option<&NetSignalSink>,
        mode: EffectMode,
        epoch: u64,
        host: Option<&str>,
        port: Option<u16>,
        method: Option<&str>,
    ) {
        if self.terminal.is_none() {
            self.terminal = Some((
                mode,
                json!({"domain":"net_access","rule_epoch":epoch,"host":host,"port":port,"method":method}),
            ));
            if let (Some(sink), Some(identity)) = (sink, &self.identity) {
                let payload = if mode == EffectMode::Deny {
                    EventPayload::NetDeny {
                        identity: identity.clone(),
                        cmd_id: self.cmd_id,
                        rule_epoch: epoch,
                    }
                } else {
                    EventPayload::NetBlock {
                        identity: identity.clone(),
                        cmd_id: self.cmd_id,
                        rule_epoch: epoch,
                    }
                };
                sink(self.environment.clone(), payload);
            }
        }
        if let Err(error) = cgroup::kill(&self.path) {
            tracing::warn!(%error, path = %self.path.display(), "network policy could not kill command");
        }
    }
}

impl Interceptor {
    pub(crate) fn install(
        manager: &mut ProcessCgroupManager,
        config: &NetworkConfig,
        state_directory: &Path,
    ) -> io::Result<Self> {
        let ca = Arc::new(tls::Ca::new(state_directory)?);
        let registry = Arc::new(config.simulators.clone());
        let (hooks, maps, listeners) = Maps::install(manager, &config.resolvers)?;
        let state = Arc::new(Mutex::new(State::default()));
        let (stop, stopped) = oneshot::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(2)
            .build()?;
        let worker = {
            let state = state.clone();
            let ca = ca.clone();
            let registry = registry.clone();
            thread::Builder::new()
                .name("ascout-network".into())
                .spawn(move || runtime.block_on(async move {
                    let requests = Arc::new(Semaphore::new(32));
                    let mut tick = tokio::time::interval(Duration::from_millis(5));
                    tokio::pin!(stopped);
                    loop {
                        tokio::select! {
                            biased;
                            _ = &mut stopped => break,
                            _ = tick.tick() => {
                                for listener in &listeners {
                                    for _ in 0..MAX_CONNECTIONS {
                                        if accept(listener, maps, &state, &ca, &registry, &requests).is_err() {
                                            break;
                                        }
                                    }
                                }
                                poll_denied(maps, &mut state.lock().unwrap());
                            }
                        }
                    }
                }))?
        };
        Ok(Self {
            _hooks: Mutex::new(hooks),
            maps,
            state,
            stop: Some(stop),
            worker: Some(worker),
            ca,
            registry,
        })
    }

    pub(crate) fn holder_fragment(&self) -> crate::runtime::launch_plan::LaunchFragment {
        self.ca.holder_fragment()
    }

    pub(crate) fn ready(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    pub(crate) fn eec(&self) -> bool {
        self.ready() && self.registry.entries().next().is_some()
    }

    pub(crate) fn bind(
        &self,
        name: &str,
        group: &Path,
        epoch: u64,
        rules: Option<&DomainEffect>,
    ) -> io::Result<()> {
        let rules = rules
            .cloned()
            .unwrap_or(DomainEffect::Mode(EffectMode::Allow));
        let holder = cgroup::id(&group.join("holder"))?;
        let background = cgroup::id(&group.join("bg"))?;
        let mode = match rules {
            DomainEffect::Mode(EffectMode::Deny) => 2,
            DomainEffect::Conditional(ref rules)
                if rules.iter().any(|rule| {
                    rule.mode == EffectMode::Deny && rule.domain.is_none() && rule.method.is_none()
                }) =>
            {
                2
            }
            _ if rules.upper_bound() == EffectMode::Allow => 0,
            _ => 1,
        };
        let mut state = self.state.lock().unwrap();
        let previous = state.environments.get(name);
        let old_groups = previous.map(|env| (env.holder, env.background));
        if previous.is_none_or(|env| env.background != background || env.rules != rules) {
            for stream in state
                .connections
                .values_mut()
                .filter(|stream| stream.environment == name)
            {
                stream.close();
            }
        }
        if let Some((old_holder, old_background)) = old_groups.filter(|(_, old)| *old != background)
        {
            self.maps.clear_environment(old_holder, old_background)?;
        }
        self.maps.environment(background, mode)?;
        if let Err(error) = self.maps.holder(holder) {
            let _ = self.maps.clear_environment(holder, background);
            return Err(error);
        }
        state.environments.insert(
            name.to_owned(),
            Environment {
                holder,
                background,
                epoch,
                rules,
            },
        );
        Ok(())
    }

    pub(crate) fn set_sink(&self, sink: Option<NetSignalSink>) {
        self.state.lock().unwrap().sink = sink;
    }

    pub(crate) fn register(
        &self,
        name: &str,
        path: &Path,
        cmd_id: u64,
        identity: Option<ExecutionIdentity>,
    ) -> io::Result<u64> {
        let group = cgroup::id(path)?;
        let mut state = self.state.lock().unwrap();
        let environment = state
            .environments
            .get(name)
            .ok_or_else(|| io::Error::other("network policy unavailable"))?;
        self.maps.command(group, environment.background)?;
        state.commands.insert(
            group,
            Command {
                environment: name.to_owned(),
                path: path.into(),
                identity,
                cmd_id,
                first: false,
                terminal: None,
                accesses: BTreeMap::new(),
                truncated: false,
            },
        );
        Ok(group)
    }

    pub(crate) fn finish(
        &self,
        group: u64,
        finalize: impl FnOnce(bool) -> (Message, bool),
    ) -> Message {
        let mut state = self.state.lock().unwrap();
        record_udp_denial(self.maps, &mut state, group);
        let rejected = state
            .commands
            .get(&group)
            .is_some_and(|command| command.terminal.is_some());
        let (mut result, background) = finalize(rejected);
        record_udp_denial(self.maps, &mut state, group);
        if let Err(error) = self.maps.clear_command(group) {
            tracing::warn!(%error, group, "could not clear network command map");
        }
        if let Some(command) = state.commands.remove(&group) {
            for connection in state
                .connections
                .values_mut()
                .filter(|stream| stream.command == Some(group))
            {
                if background && command.terminal.is_none() {
                    connection.command = None;
                } else {
                    connection.close();
                }
            }
            if let Some((terminal, facts)) = command.terminal {
                let field = if terminal == EffectMode::Deny {
                    "policy_deny"
                } else {
                    "effect_net_blocked"
                };
                result.meta[field] = facts;
            }
            result.meta["action_net_accesses"] = json!({"accesses": command.accesses.into_values().collect::<Vec<_>>(), "truncated": command.truncated});
        }
        result
    }

    pub(crate) fn release(&self, name: &str) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        for connection in state
            .connections
            .values_mut()
            .filter(|stream| stream.environment == name)
        {
            connection.close();
        }
        if let Some(env) = state.environments.get(name) {
            self.maps.clear_environment(env.holder, env.background)?;
            state.environments.remove(name);
        }
        Ok(())
    }
}

impl Drop for Interceptor {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn record_udp_denial(maps: Maps, state: &mut State, group: u64) {
    if let Some(command) = state.commands.get_mut(&group)
        && command.terminal.is_none()
        && maps.denied(group).unwrap_or(false)
        && let Some(environment) = state.environments.get(&command.environment)
    {
        command.truncated = true;
        command.observe(state.sink.as_ref(), environment.epoch);
        command.terminate(
            state.sink.as_ref(),
            EffectMode::Deny,
            environment.epoch,
            None,
            None,
            None,
        );
    }
}

fn poll_denied(maps: Maps, state: &mut State) {
    let groups: Vec<_> = state.commands.keys().copied().collect();
    for group in groups {
        record_udp_denial(maps, state, group);
    }
}

fn accept(
    listener: &TcpListener,
    maps: Maps,
    shared: &Arc<Mutex<State>>,
    ca: &Arc<tls::Ca>,
    registry: &Arc<SimulatableRegistry>,
    requests: &Arc<Semaphore>,
) -> io::Result<()> {
    let (client, _) = listener.accept()?;
    let Ok((group, target)) = maps.original(&client) else {
        return Ok(());
    };
    client.set_nonblocking(true)?;
    let client = tokio::net::TcpStream::from_std(client)?;
    let (cancellation, closed) = watch::channel(false);
    let key = {
        let mut state = shared.lock().unwrap();
        let command = state.commands.get(&group);
        let environment = command
            .map(|command| command.environment.clone())
            .or_else(|| {
                state
                    .environments
                    .iter()
                    .find(|(_, env)| env.background == group)
                    .map(|(name, _)| name.clone())
            });
        let Some(environment) = environment else {
            return Ok(());
        };
        if state.connections.len() >= MAX_CONNECTIONS {
            if let Some(command) = state.commands.get_mut(&group) {
                command.truncated = true;
            }
            return Ok(());
        }
        let command = command.map(|_| group);
        state.sequence += 1;
        let key = state.sequence;
        state.connections.insert(
            key,
            Connection {
                environment,
                command,
                cancellation,
            },
        );
        key
    };
    let state = shared.clone();
    let proxy = proxy::Proxy {
        shared: state.clone(),
        key,
        target,
        ca: ca.clone(),
        registry: registry.clone(),
        requests: requests.clone(),
    };
    tokio::spawn(async move {
        proxy.forward(client, closed).await;
        state.lock().unwrap().connections.remove(&key);
    });
    Ok(())
}

impl State {
    fn rules<T>(&self, key: u64, read: impl FnOnce(&DomainEffect) -> T) -> Option<T> {
        let connection = self
            .connections
            .get(&key)
            .filter(|connection| !*connection.cancellation.borrow())?;
        if connection
            .command
            .and_then(|group| self.commands.get(&group))
            .is_some_and(|command| command.terminal.is_some())
        {
            return None;
        }
        let environment = self.environments.get(&connection.environment)?;
        Some(read(&environment.rules))
    }

    fn observe(
        &mut self,
        key: u64,
        mode: EffectMode,
        host: &str,
        port: u16,
        method: Option<&str>,
        simulated: bool,
        close: bool,
    ) {
        let Some(connection) = self.connections.get_mut(&key) else {
            return;
        };
        if *connection.cancellation.borrow() {
            return;
        }
        let epoch = self.environments[&connection.environment].epoch;
        if mode > EffectMode::Simulate && close {
            connection.close();
        }
        if let Some(command) = connection
            .command
            .and_then(|group| self.commands.get_mut(&group))
        {
            command.record(host, port, method, simulated);
            command.observe(self.sink.as_ref(), epoch);
            if mode > EffectMode::Simulate {
                command.terminate(
                    self.sink.as_ref(),
                    mode,
                    epoch,
                    Some(host),
                    Some(port),
                    method,
                );
            }
        }
    }
}

pub(crate) struct NetworkBackend(pub NetworkConfig);

impl crate::runtime::backend::Backend for NetworkBackend {
    fn backend_id(&self) -> &str {
        "network"
    }
    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            branch_environment: true,
            ..Default::default()
        }
    }
    fn network_config(&self) -> Option<&NetworkConfig> {
        Some(&self.0)
    }
    fn acceptance_state_is_shared(&self) -> bool {
        true
    }
    fn establish(
        &self,
        _: &crate::runtime::backend::BackendContext,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        Ok(())
    }
    fn branch(
        &self,
        _: &crate::runtime::backend::BackendContext,
        _: &str,
        _: &str,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        Ok(())
    }
    fn suspend(
        &self,
        _: &crate::runtime::backend::BackendContext,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        Ok(())
    }
    fn resume(
        &self,
        _: &crate::runtime::backend::BackendContext,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        Ok(())
    }
    fn terminate(
        &self,
        _: &crate::runtime::backend::BackendContext,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        Ok(())
    }
    fn cleanup(
        &self,
        _: &crate::runtime::backend::BackendContext,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        Ok(())
    }
    fn state(&self, _: &str) -> Option<crate::protocol::contract::EnvironmentState> {
        None
    }
    fn environments(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests;
