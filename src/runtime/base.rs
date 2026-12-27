use crate::protocol::contract::{AdapterMessage, Event};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};

use super::agent_supervisor::AgentSupervisor;
use super::backend::{
    Backend, BackendAction, BackendActionResult, BackendContext, BackendError, BackendExecution,
    CancelHandle,
};
use super::backend_registry::{BackendInterface, BackendRegistry};

#[cfg(test)]
#[path = "base_replacement_tests.rs"]
mod replacement_tests;
use super::coordination::{ActionAdmission, Control, ControlAdmission, Coordination};
use super::launch_plan::LaunchFragment;
use super::lifecycle::{Lifecycle, OperationGuard};
use super::selection::{BackendConnection, BackendOperation, BackendPolicy, merge_launch_fragment};
use crate::protocol::contract::{
    AgentLaunch, BackendState, EnvironmentState, FilesystemResult, RuntimeCapabilities,
};

pub struct BaseRuntime {
    id: String,
    connections: Vec<BackendConnection>,
    policy: BackendPolicy,
    registry: Arc<BackendRegistry>,
    lifecycle: Arc<Lifecycle>,
    sessions: Mutex<Sessions>,
    signal_routing: Once,
    next_session: AtomicU64,
    /// 部分创建失败时仅保留仍持有资源的参与者。清理后保留记录以解释最终状态。
    participants: Mutex<HashMap<String, Vec<String>>>,
    lazy_environments: Mutex<HashMap<String, LazyEnvironment>>,
    marks: Mutex<BTreeSet<(String, String)>>,
    deferred_release_marks: Mutex<BTreeSet<(String, String)>>,
    coordination: Arc<Coordination>,
    effect_branches: Mutex<HashMap<String, String>>,
    eec: Arc<super::eec::Coordinator>,
}

struct LazyEnvironment {
    parent_environment_id: String,
    session_id: Option<u64>,
    task_id: Option<String>,
    base_mark_id: Option<String>,
    agent_launch: Option<AgentLaunch>,
    effect_rules: Option<(String, crate::protocol::contract::DomainEffectRules)>,
    state: EnvironmentState,
    materialize_lock: Arc<Mutex<()>>,
}

struct Sessions {
    owners: HashMap<String, u64>,
    active: HashMap<u64, Session>,
    hosts: HashMap<Option<u64>, Arc<AgentSupervisor>>,
}
struct Session {
    environments: Vec<String>,
    out: std::sync::mpsc::Sender<AdapterMessage>,
}
impl Default for Sessions {
    fn default() -> Self {
        Self {
            owners: HashMap::new(),
            active: HashMap::new(),
            hosts: HashMap::from([(None, Arc::default())]),
        }
    }
}

pub(super) struct ExecutionAdmission {
    // Unregister the action before releasing the Runtime shutdown reservation.
    _action: ActionAdmission,
    _operation: OperationGuard,
    context: BackendContext,
    cancel: CancelHandle,
}

impl BaseRuntime {
    pub fn new(id: impl Into<String>, backend: Arc<dyn Backend>) -> Self {
        let backend_id = backend.backend_id().to_owned();
        Self {
            id: id.into(),
            connections: vec![BackendConnection {
                id: backend_id.clone(),
                backend,
            }],
            policy: BackendPolicy::single(backend_id),
            registry: Arc::new(BackendRegistry::default()),
            coordination: Arc::default(),
            lifecycle: Arc::new(Lifecycle::default()),
            sessions: Mutex::default(),
            signal_routing: Once::new(),
            next_session: AtomicU64::new(1),
            participants: Mutex::new(HashMap::new()),
            lazy_environments: Mutex::default(),
            marks: Mutex::default(),
            deferred_release_marks: Mutex::default(),
            effect_branches: Mutex::default(),
            eec: Arc::default(),
        }
    }

    pub(super) fn open_session(
        self: &Arc<Self>,
        out: std::sync::mpsc::Sender<AdapterMessage>,
    ) -> u64 {
        self.signal_routing.call_once(|| {
            let runtime = Arc::downgrade(self);
            self.set_first_write_sink(Some(Arc::new(move |signal| {
                if let (Some(runtime), Some(identity)) = (runtime.upgrade(), signal.identity) {
                    runtime.route_event(Event {
                        environment_id: signal.environment_id,
                        request_id: None,
                        payload: crate::protocol::contract::EventPayload::FirstWrite {
                            identity,
                            cmd_id: signal.cmd_id,
                            rule_epoch: signal.rule_epoch,
                            path: signal.path.map(|path| path.to_string_lossy().into_owned()),
                        },
                    });
                }
            })));
            let runtime = Arc::downgrade(self);
            self.set_net_signal_sink(Some(Arc::new(move |environment_id, payload| {
                if let Some(runtime) = runtime.upgrade() {
                    runtime.route_event(Event {
                        environment_id,
                        request_id: None,
                        payload,
                    });
                }
            })));
            let runtime = Arc::downgrade(self);
            self.set_fork_point_sink(Some(Arc::new(move |parent, cancel, snapshot| {
                let Some(runtime) = runtime.upgrade() else { return Ok(()) };
                let mut identity = parent.execution_identity.clone().unwrap_or_else(|| {
                    crate::protocol::contract::ExecutionIdentity {
                        branch_id: String::new(), action_id: String::new(),
                    }
                });
                if let Some(id) = &parent.tool_call_id {
                    identity.action_id.clone_from(id);
                }
                if identity.action_id.is_empty() || cancel.is_cancelled() { return Ok(()) }
                let parent_id = &parent.environment_id;
                let Some(owner) = runtime.sessions.lock().unwrap().owners.get(parent_id).copied() else {
                    return Ok(());
                };
                let child = BackendContext {
                    environment_id: super::identity::allocate(|id| runtime.state(id).is_some()),
                    parent_environment_id: Some(parent_id.clone()),
                    session_id: Some(owner),
                    ..parent.clone()
                };
                // Only the invoking filesystem is quiesced. A compound branch
                // route cannot be reconstructed from that one snapshot.
                let (route, _) = runtime.selected(&child, BackendOperation::Branch)?;
                let (operations, _) = runtime.selected_existing(parent, BackendOperation::EnvironmentOperation)?;
                if route.len() != 1 || operations.len() != 1 || route[0].id != operations[0].id {
                    return Ok(());
                }
                runtime.create_participants(&child, BackendOperation::Branch, |_| snapshot(&child.environment_id))?;
                let delivered = {
                    let mut sessions = runtime.sessions.lock().unwrap();
                    let active = sessions.owners.get(parent_id) == Some(&owner) && !cancel.is_cancelled();
                    if active && let Some(session) = sessions.active.get_mut(&owner)
                        && session.out.send(AdapterMessage::Event(Event {
                            environment_id: parent_id.clone(), request_id: None,
                            payload: crate::protocol::contract::EventPayload::ForkPointReached {
                                identity, forked_env_id: child.environment_id.clone(),
                            },
                        })).is_ok()
                    {
                        session.environments.push(child.environment_id.clone());
                        sessions.owners.insert(child.environment_id.clone(), owner);
                        true
                    } else { false }
                };
                if !delivered {
                    runtime.cleanup_environment(&child)?;
                }
                Ok(())
            })));
        });
        let id = self.next_session.fetch_add(1, Ordering::Relaxed);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.active.insert(
            id,
            Session {
                environments: Vec::new(),
                out,
            },
        );
        sessions.hosts.insert(Some(id), Arc::default());
        id
    }

    fn route_event(&self, event: Event) {
        let sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions
            .owners
            .get(&event.environment_id)
            .and_then(|id| sessions.active.get(id))
        {
            let _ = session.out.send(AdapterMessage::Event(event));
        }
    }

    pub(super) fn owns_environment(&self, session: Option<u64>, environment: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .owners
            .get(environment)
            .copied()
            == session
    }

    pub(super) fn session_environments(&self, session: u64) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap()
            .active
            .get(&session)
            .map_or_else(Vec::new, |s| s.environments.clone())
    }

    fn claim_environment(&self, context: &BackendContext) {
        if let Some(id) = context.session_id {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.owners.insert(context.environment_id.clone(), id);
            sessions
                .active
                .get_mut(&id)
                .unwrap()
                .environments
                .push(context.environment_id.clone());
        }
    }

    fn forget_environment(&self, environment: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(id) = sessions.owners.remove(environment)
            && let Some(session) = sessions.active.get_mut(&id)
        {
            session.environments.retain(|entry| entry != environment);
        }
    }

    pub(super) fn close_session(&self, id: u64) -> Result<(), BackendError> {
        let (session, host) = {
            let mut sessions = self.sessions.lock().unwrap();
            (
                sessions.active.remove(&id),
                sessions.hosts.remove(&Some(id)),
            )
        };
        let mut failure = BackendError::new(format!("control session {id} cleanup incomplete"));
        if let Some(host) = host
            && let Err(error) = host.stop()
        {
            failure.add_cleanup_failure("Agent host", error.to_string());
        }
        for environment in session
            .into_iter()
            .flat_map(|s| s.environments.into_iter().rev())
        {
            if let Err(error) = self.cleanup_environment(&BackendContext::new(&environment)) {
                // Keep ownership reserved until process shutdown, even though the owner has gone.
                failure.add_cleanup_failure(&environment, error.to_string());
            }
        }
        if failure.cleanup_failures.is_empty() {
            Ok(())
        } else {
            Err(failure)
        }
    }

    pub fn eec(&self) -> &super::eec::Coordinator {
        &self.eec
    }

    pub fn with_policy(
        id: impl Into<String>,
        connections: Vec<BackendConnection>,
        policy: BackendPolicy,
    ) -> Result<Self, BackendError> {
        Self::validate_policy(&policy, connections.iter().map(|entry| entry.id.as_str()))?;
        let eec = Arc::new(super::eec::Coordinator::default());
        let mut networks = connections.iter().filter(|connection| connection.backend.network_config().is_some());
        if let Some(network) = networks.next() {
            if networks.next().is_some() {
                return Err(BackendError::new("multiple network backends configured"));
            }
            if policy.default.contains(&network.id)
                || policy.routes.iter().any(|route| route.backends.contains(&network.id))
            {
                return Err(BackendError::new("network backend cannot be an execution route"));
            }
            let mut config = network.backend.network_config().unwrap().clone();
            config.eec = eec.clone();
            for connection in &connections {
                connection.backend.configure_network(&config);
            }
        }
        Ok(Self {
            id: id.into(),
            connections,
            policy,
            registry: Arc::new(BackendRegistry::default()),
            coordination: Arc::default(),
            lifecycle: Arc::new(Lifecycle::default()),
            sessions: Mutex::default(),
            signal_routing: Once::new(),
            next_session: AtomicU64::new(1),
            participants: Mutex::new(HashMap::new()),
            lazy_environments: Mutex::default(),
            marks: Mutex::default(),
            deferred_release_marks: Mutex::default(),
            effect_branches: Mutex::default(),
            eec,
        })
    }

    pub fn from_registry(
        id: impl Into<String>,
        policy: BackendPolicy,
        registry: Arc<BackendRegistry>,
    ) -> Result<Self, BackendError> {
        Self::validate_policy(&policy, registry.ids())?;
        for id in registry.ids() {
            if policy.routes.iter().any(|route| {
                route.operation.is_some_and(BackendOperation::is_filesystem)
                    && route.backends.iter().any(|backend| backend == id)
            }) {
                registry.require_interface(id, BackendInterface::Filesystem)?;
            }
        }
        let mut connections: Vec<BackendConnection> = Vec::new();
        for id in registry.ids() {
            match registry
                .instantiate(id)
                .and_then(|backend| BackendConnection::new(id.to_owned(), backend))
            {
                Ok(connection) => connections.push(connection),
                Err(mut error) => {
                    for previous in connections.iter().rev() {
                        if let Err(cleanup) = previous.backend.shutdown() {
                            error.add_cleanup_failure(&previous.id, cleanup.to_string());
                        }
                    }
                    return Err(error);
                }
            }
        }
        let mut runtime = Self::with_policy(id, connections, policy)?;
        runtime.registry = registry;
        Ok(runtime)
    }

    pub(super) fn is_closing(&self) -> bool {
        self.lifecycle.is_closed()
    }

    pub(super) fn enter_operation(&self) -> Result<OperationGuard, &'static str> {
        self.lifecycle.enter()
    }

    pub(super) fn control<'a>(
        &'a self,
        environments: impl IntoIterator<Item = &'a str>,
        control: Control,
    ) -> Result<(ControlAdmission<'a>, OperationGuard), BackendError> {
        let operation = self.enter_operation().map_err(BackendError::new)?;
        let admission = self
            .coordination
            .control(environments, control)
            .map_err(BackendError::new)?;
        Ok((admission, operation))
    }

    pub fn launch_agent(
        &self,
        context: &BackendContext,
        launch: &AgentLaunch,
    ) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Exclusive)?;
        if let Some(entry) = self
            .lazy_environments
            .lock()
            .unwrap()
            .get_mut(&context.environment_id)
        {
            entry.agent_launch = Some(launch.clone());
            return Ok(());
        }
        self.launch_agent_materialized(context, launch)
    }

    fn launch_agent_materialized(
        &self,
        context: &BackendContext,
        launch: &AgentLaunch,
    ) -> Result<(), BackendError> {
        let fragment = self.launch_fragment(context, launch)?;
        let host = self
            .sessions
            .lock()
            .unwrap()
            .hosts
            .get(&context.session_id)
            .cloned()
            .ok_or_else(|| BackendError::new("control session has closed"))?;
        host.launch(launch, &fragment.env)?;
        // Reserve startup under the admission lock so cleanup waits for it.
        let _startup = self.enter_operation().map_err(BackendError::new)?;
        self.start_environment_execution(context, launch)
    }

    pub fn mark_environment(
        &self,
        context: &BackendContext,
        mark_id: &str,
    ) -> Result<bool, BackendError> {
        self.ensure_materialized(&context.environment_id)?;
        let _control = self.control([context.environment_id.as_str()], Control::Exclusive)?;
        if !matches!(
            self.state(&context.environment_id),
            Some(EnvironmentState::Available | EnvironmentState::Suspended)
        ) {
            return Err(BackendError::new("environment cannot be marked"));
        }
        let (connections, _) =
            self.selected_existing(context, BackendOperation::MarkEnvironment)?;
        let mut marked = false;
        for connection in connections {
            marked |= connection.backend.mark_environment(context, mark_id)?;
        }
        if marked {
            self.marks
                .lock()
                .unwrap()
                .insert((context.environment_id.clone(), mark_id.to_owned()));
        }
        Ok(marked)
    }

    pub fn release_mark(
        &self,
        context: &BackendContext,
        mark_id: &str,
    ) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Exclusive)?;
        let needed_by_lazy = self.lazy_environments.lock().unwrap().values().any(|entry| {
            entry.parent_environment_id == context.environment_id
                && entry.base_mark_id.as_deref() == Some(mark_id)
        });
        if needed_by_lazy {
            self.deferred_release_marks
                .lock()
                .unwrap()
                .insert((context.environment_id.clone(), mark_id.to_owned()));
            return Ok(());
        }
        self.marks
            .lock()
            .unwrap()
            .remove(&(context.environment_id.clone(), mark_id.to_owned()));
        self.release_mark_materialized(context, mark_id)
    }

    fn release_mark_materialized(
        &self,
        context: &BackendContext,
        mark_id: &str,
    ) -> Result<(), BackendError> {
        let (connections, _) = self.selected_existing(context, BackendOperation::ReleaseMark)?;
        for connection in connections {
            connection.backend.release_mark(context, mark_id)?;
        }
        Ok(())
    }

    pub fn compare_paths(
        &self,
        context: &BackendContext,
        source_environment_id: &str,
        files: &[String],
        dirs: &[String],
    ) -> Result<crate::protocol::contract::PathComparison, BackendError> {
        self.ensure_materialized(&context.environment_id)?;
        self.ensure_materialized(source_environment_id)?;
        let (connections, _) = self.selected_existing(context, BackendOperation::ComparePaths)?;
        let mut result = crate::protocol::contract::PathComparison::default();
        for connection in connections {
            let part = connection.backend.compare_paths(
                context,
                source_environment_id,
                files,
                dirs,
            )?;
            result.unchanged_files.extend(part.unchanged_files);
            result.unchanged_dirs.extend(part.unchanged_dirs);
        }
        Ok(result)
    }

    pub fn accept_environment<'a>(
        &self,
        target: &'a BackendContext,
        source: &'a str,
        full: bool,
        part: Option<&crate::protocol::contract::PartSelection>,
        replace: bool,
        target_suspended: bool,
    ) -> Result<(&'a str, FilesystemResult), BackendError> {
        use crate::protocol::contract::{Acceptance, PartSelection};
        if !full && part.is_none() {
            return Err(BackendError::new("part acceptance requires a selection"));
        }
        if source == target.environment_id && (!full || part.is_some() || target_suspended) {
            return Err(BackendError::new(
                "acceptance in place requires full acceptance without a suspended target",
            ));
        }
        if let Some(PartSelection { results }) = part
            && !PartSelection::valid_results(results)
        {
            return Err(BackendError::new("invalid part result dependencies"));
        }
        if replace {
            if !full || part.is_some() || !target_suspended || source == target.environment_id {
                return Err(BackendError::new("replacement requires a distinct, suspended target and full acceptance"));
            }
            self.ensure_materialized(source)?;
        }
        let notification_only = part.filter(|selection| !full && selection.is_notification_only());
        let environments = std::iter::once(target.environment_id.as_str())
            .chain(notification_only.is_none().then_some(source));
        let _control = self.control(environments, Control::Drain)?;
        let source_context = BackendContext {
            environment_id: source.to_owned(),
            ..target.clone()
        };
        self.ensure_available(&source_context)?;
        let full_receipt = || FilesystemResult {
            acceptance: Some(Acceptance::Full),
            ..Default::default()
        };
        if source == target.environment_id {
            self.promote(&source_context)?;
            return Ok((source, full_receipt()));
        }
        if target_suspended {
            if self.state(&target.environment_id) != Some(EnvironmentState::Suspended) {
                return Err(BackendError::new("acceptance target is not suspended"));
            }
        } else {
            self.ensure_available(target)?;
        }
        if self.is_lazy(source) {
            let results_only = part.filter(|selection| selection.results_only());
            let receipt = |selection: &PartSelection| FilesystemResult {
                acceptance: Some(selection.results_only_receipt()),
                ..Default::default()
            };
            if !target_suspended {
                self.suspend_locked(target)?;
            }
            let mut result = (|| {
                if full {
                    self.eec.accept(source, &target.environment_id);
                    let released_mark = {
                        let mut lazy = self.lazy_environments.lock().unwrap();
                        for entry in lazy.values_mut() {
                            if entry.parent_environment_id == source {
                                entry.parent_environment_id = target.environment_id.clone();
                            }
                        }
                        lazy.remove(source)
                            .map(|entry| (entry.parent_environment_id, entry.base_mark_id))
                    };
                    if let Some((parent_id, base_mark_id)) = released_mark {
                        self.maybe_release_deferred_mark(&parent_id, base_mark_id.as_deref());
                    }
                    Ok(full_receipt())
                } else if let Some(selection) = results_only {
                    Ok(receipt(selection))
                } else {
                    Err(BackendError::new(
                        "unmaterialized environment has no files to transfer",
                    ))
                }
            })();
            if !target_suspended
                && let Err(resume) = self.resume_locked(target)
            {
                let mut failure = result
                    .err()
                    .unwrap_or_else(|| BackendError::new("could not resume acceptance target"));
                failure.add_cleanup_failure("runtime", resume.to_string());
                result = Err(failure);
            }
            return result.map(|receipt| (target.environment_id.as_str(), receipt));
        }
        let participants = self.participants_for(&target.environment_id);
        if participants != self.participants_for(source) {
            return Err(BackendError::new(
                "accept requires matching Backend participants",
            ));
        }
        let participants = participants.ok_or_else(|| BackendError::new("unknown target"))?;
        if replace && !self.eec.can_replace(&target.environment_id) {
            return Err(BackendError::new("replacement target has published or uncertain external effects"));
        }
        let isolated: Vec<_> = self
            .connections
            .iter()
            .filter(|connection| {
                participants.contains(&connection.id)
                    && !connection.backend.acceptance_state_is_shared()
            })
            .collect();
        if replace || full
            && isolated
                .iter()
                .all(|c| !c.backend.supports_state_transfer())
        {
            self.promote(&source_context)?;
            return Ok((source, full_receipt()));
        }
        if !target_suspended {
            self.execute_lifecycle_existing(target, BackendOperation::Suspend)?;
        }
        let results_only = part.filter(|selection| selection.results_only());
        let receipt = |selection: &PartSelection| FilesystemResult {
            acceptance: Some(selection.results_only_receipt()),
            ..Default::default()
        };
        let mut result = (|| {
            if let Some(selection) = notification_only {
                return Ok(receipt(selection));
            }
            for connection in &isolated {
                if connection.backend.supports_state_transfer() {
                    connection.backend.drain_acceptance(&source_context)?;
                }
            }
            if !full && let Some(selection) = results_only {
                Ok(receipt(selection))
            } else if isolated.len() > 1 {
                results_only.map(receipt).ok_or_else(|| {
                    BackendError::new(
                        "state transfer across multiple isolated Backends is unsupported",
                    )
                })
            } else if let Some(connection) = isolated
                .first()
                .filter(|c| c.backend.supports_state_transfer())
            {
                match connection.backend.accept_state(target, source, full, part) {
                    Err(error) if full && results_only.is_some() && !error.is_partial() => {
                        Ok(receipt(results_only.unwrap()))
                    }
                    receipt => receipt,
                }
            } else {
                Err(BackendError::new(
                    "the selected filesystem scopes have no isolated Backend",
                ))
            }
        })();
        if result.as_ref().is_ok_and(|receipt| receipt.acceptance == Some(Acceptance::Full)) {
            self.eec.accept(source, &target.environment_id);
        }
        if !target_suspended
            && let Err(resume) = self.execute_lifecycle_existing(target, BackendOperation::Resume)
        {
            let mut failure = result
                .err()
                .unwrap_or_else(|| BackendError::new("could not resume acceptance target"));
            failure.add_cleanup_failure("runtime", resume.to_string());
            result = Err(failure);
        }
        result.map(|receipt| (target.environment_id.as_str(), receipt))
    }

    pub fn branch_environment(
        &self,
        context: &BackendContext,
        launch: Option<&AgentLaunch>,
        lazy: bool,
    ) -> Result<String, BackendError> {
        let parent = &context.environment_id;
        if lazy {
            let _control = self.control([parent.as_str()], Control::Exclusive)?;
            if !matches!(
                self.state(parent),
                Some(EnvironmentState::Available | EnvironmentState::Suspended)
            ) {
                return Err(BackendError::new("parent Environment cannot be branched"));
            }
            let child = super::identity::allocate(|id| self.state(id).is_some());
            let child_context = BackendContext {
                environment_id: child.clone(),
                parent_environment_id: Some(parent.clone()),
                ..context.clone()
            };
            self.claim_environment(&child_context);
            if let Err(error) = self.eec.fork(Some(parent), &child) {
                self.forget_environment(&child);
                return Err(BackendError::new(error.to_string()));
            }
            self.lazy_environments.lock().unwrap().insert(
                child.clone(),
                LazyEnvironment {
                    parent_environment_id: parent.clone(),
                    session_id: context.session_id,
                    task_id: context.task_id.clone(),
                    base_mark_id: context.base_mark_id.clone(),
                    agent_launch: launch.cloned(),
                    effect_rules: None,
                    state: EnvironmentState::Available,
                    materialize_lock: Arc::new(Mutex::new(())),
                },
            );
            return Ok(child);
        }
        self.ensure_materialized(parent)?;
        let _control = self.control([parent.as_str()], Control::Exclusive)?;
        let child = super::identity::allocate(|id| self.state(id).is_some());
        let child_context = BackendContext {
            environment_id: child.clone(),
            parent_environment_id: Some(parent.clone()),
            ..context.clone()
        };
        self.establish_ownership(&child_context, BackendOperation::Branch, |backend| {
            backend.branch(&child_context, parent, &child)
        })?;
        if let Some(launch) = launch {
            self.launch_agent(&child_context, launch)
                .map_err(|mut error| {
                    error.created_environment_id = Some(child.clone());
                    error
                })?;
        }
        Ok(child)
    }

    fn is_lazy(&self, environment_id: &str) -> bool {
        self.lazy_environments
            .lock()
            .unwrap()
            .contains_key(environment_id)
    }

    fn ensure_materialized(&self, environment_id: &str) -> Result<(), BackendError> {
        if self.try_materialize(environment_id)?.is_some() {
            return Err(BackendError::new("cannot materialize a branch while its parent is suspended"));
        }
        Ok(())
    }

    pub(super) fn prepare_execution(&self, environment_id: &str, cancelled: impl Fn() -> bool) -> Result<(), BackendError> {
        loop {
            if cancelled() {
                return Err(BackendError::interrupted());
            }
            let Some(parent) = self.try_materialize(environment_id)? else { return Ok(()); };
            // Neither the parent's gate nor the child's materialization lock is held here.
            self.coordination.wait_until(&parent, &cancelled, || self.state(&parent) != Some(EnvironmentState::Suspended))
                .map_err(BackendError::new)?;
        }
    }

    pub(super) fn wake_execution_waiters(&self) {
        self.coordination.wake_waiters();
    }

    /// Returns the suspended ancestor that must resume before materialization.
    fn try_materialize(&self, environment_id: &str) -> Result<Option<String>, BackendError> {
        let lock = {
            let lazy = self.lazy_environments.lock().unwrap();
            let Some(entry) = lazy.get(environment_id) else {
                return Ok(None);
            };
            Arc::clone(&entry.materialize_lock)
        };
        let _guard = lock.lock().unwrap();
        let (parent_id, session_id, task_id, base_mark_id, agent_launch, effect_rules, state) = {
            let lazy = self.lazy_environments.lock().unwrap();
            let Some(entry) = lazy.get(environment_id) else {
                return Ok(None);
            };
            (
                entry.parent_environment_id.clone(),
                entry.session_id,
                entry.task_id.clone(),
                entry.base_mark_id.clone(),
                entry.agent_launch.clone(),
                entry.effect_rules.clone(),
                entry.state,
            )
        };
        if state == EnvironmentState::Terminated {
            return Err(BackendError::new("Environment has been terminated"));
        }
        // Materialize parent first so the backend snapshot/overlay chain stays strictly intact.
        if let Some(suspended) = self.try_materialize(&parent_id)? {
            return Ok(Some(suspended));
        }
        let resolved_mark = base_mark_id.as_ref().and_then(|mark_id| {
            if mark_id == "initial"
                || self
                    .marks
                    .lock()
                    .unwrap()
                    .contains(&(parent_id.clone(), mark_id.clone()))
            {
                Some(mark_id.clone())
            } else {
                None
            }
        });
        let child_context = BackendContext {
            session_id,
            execution_identity: None,
            tool_call_id: None,
            operation_id: format!("materialize-{environment_id}"),
            generation: 0,
            task_id,
            environment_id: environment_id.to_owned(),
            parent_environment_id: Some(parent_id.clone()),
            base_mark_id: resolved_mark,
            target_mount_pid: None,
            target_mount_namespace: None,
        };
        {
            let _operation = self.enter_operation().map_err(BackendError::new)?;
            let Some(_parent_control) = self.coordination.control_if([parent_id.as_str()], Control::Exclusive,
                || self.state(&parent_id) != Some(EnvironmentState::Suspended),
            ).map_err(BackendError::new)? else {
                return Ok(Some(parent_id));
            };
            if let Err(error) = self.create_participants_inner(
                &child_context,
                BackendOperation::Branch,
                false,
                |backend| backend.branch(&child_context, &parent_id, environment_id),
            ) {
                if error.created_environment_id.is_some() {
                    self.lazy_environments.lock().unwrap().remove(environment_id);
                }
                return Err(error);
            }
        }
        self.lazy_environments.lock().unwrap().remove(environment_id);
        self.maybe_release_deferred_mark(&parent_id, base_mark_id.as_deref());
        if let Some((branch_id, rules)) = effect_rules {
            self.bind_effect_rules_materialized(&child_context, &branch_id, &rules)?;
        }
        if let Some(launch) = agent_launch {
            self.launch_agent_materialized(&child_context, &launch)?;
        }
        if state == EnvironmentState::Suspended {
            self.execute_lifecycle_existing(&child_context, BackendOperation::Suspend)?;
        }
        Ok(None)
    }

    fn maybe_release_deferred_mark(&self, parent_id: &str, base_mark_id: Option<&str>) {
        let Some(mark_id) = base_mark_id else { return };
        let still_needed = self.lazy_environments.lock().unwrap().values().any(|entry| {
            entry.parent_environment_id == parent_id
                && entry.base_mark_id.as_deref() == Some(mark_id)
        });
        if still_needed {
            return;
        }
        let key = (parent_id.to_owned(), mark_id.to_owned());
        if self.deferred_release_marks.lock().unwrap().remove(&key) {
            self.marks.lock().unwrap().remove(&key);
            let context = BackendContext::new(parent_id);
            let _ = self.release_mark_materialized(&context, mark_id);
        }
    }

    fn validate_policy<'a>(
        policy: &BackendPolicy,
        ids: impl Iterator<Item = &'a str>,
    ) -> Result<(), BackendError> {
        let mut unique = BTreeSet::new();
        for id in ids {
            if !unique.insert(id.to_owned()) {
                return Err(BackendError::new(format!(
                    "duplicate Runtime Backend id {id}"
                )));
            }
        }
        if unique.is_empty() {
            return Err(BackendError::new("Runtime requires at least one Backend"));
        }
        policy.validate(&unique)?;
        if unique.len() > 1 && policy.default.is_empty() && policy.routes.is_empty() {
            return Err(BackendError::new(
                "multiple Runtime Backends require an explicit Backend Policy",
            ));
        }
        Ok(())
    }

    fn shutdown_connections(&self) -> Result<(), BackendError> {
        let mut failure = BackendError::new("Runtime shutdown partially failed");
        for connection in self.connections.iter().rev() {
            if let Err(error) = connection.backend.shutdown() {
                failure.add_cleanup_failure(&connection.id, error.to_string());
            }
        }
        if failure.cleanup_failures.is_empty() {
            Ok(())
        } else {
            Err(failure)
        }
    }

    pub fn policy(&self) -> &BackendPolicy {
        &self.policy
    }

    fn selected(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
    ) -> Result<(Vec<&BackendConnection>, Option<String>), BackendError> {
        let selection = self.policy.select(context, operation)?;
        let mut result = Vec::with_capacity(selection.backend_ids.len());
        for id in &selection.backend_ids {
            let Some(connection) = self.connections.iter().find(|value| value.id == *id) else {
                return Err(BackendError::new(format!(
                    "Runtime Policy selected unknown Backend {id}"
                )));
            };
            result.push(connection);
        }
        Ok((result, selection.output_backend))
    }

    fn selected_existing(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
    ) -> Result<(Vec<&BackendConnection>, Option<String>), BackendError> {
        let (selected, output_backend) = self.selected(context, operation)?;
        let participants = self
            .participants_for(&context.environment_id)
            .ok_or_else(|| {
                BackendError::new(format!(
                    "environment {} has no recorded Backend participants",
                    context.environment_id
                ))
            })?;
        let selected_ids: BTreeSet<_> = selected
            .iter()
            .map(|connection| connection.id.as_str())
            .collect();
        let participant_ids: BTreeSet<_> = participants.iter().map(String::as_str).collect();
        if !selected_ids.is_subset(&participant_ids) {
            return Err(BackendError::new(format!(
                "Runtime Policy selection does not match participants for environment {}",
                context.environment_id
            )));
        }
        Ok((selected, output_backend))
    }

    fn ensure_available(&self, context: &BackendContext) -> Result<(), BackendError> {
        if self.state(&context.environment_id) == Some(EnvironmentState::Available) {
            Ok(())
        } else {
            Err(BackendError::new("Environment is not available"))
        }
    }

    fn execute_outputs<F>(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
        cancel: &CancelHandle,
        mut call: F,
    ) -> Result<BackendExecution, BackendError>
    where
        F: FnMut(
            &BackendConnection,
            &BackendContext,
            &CancelHandle,
        ) -> Result<BackendExecution, BackendError>,
    {
        let (connections, output_backend) = self.selected_existing(context, operation)?;
        let ids: Vec<_> = connections
            .iter()
            .map(|connection| connection.id.clone())
            .collect();
        let mut outputs = Vec::new();
        let mut completed = Vec::new();
        for (index, connection) in connections.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(BackendError::interrupted()
                    .with_completed(completed)
                    .with_remaining(ids[index..].to_vec())
                    .with_outputs(outputs));
            }
            match call(connection, context, cancel) {
                Ok(execution) => {
                    outputs.extend(normalize_outputs(&connection.id, execution.outputs));
                    completed.push(connection.id.clone());
                }
                Err(mut error) => {
                    outputs.extend(normalize_outputs(
                        &connection.id,
                        std::mem::take(&mut error.outputs),
                    ));
                    error.message = format!(
                        "Backend {} failed during {:?}: {}",
                        connection.id, operation, error.message
                    );
                    error.completed = completed;
                    error.remaining = ids[index..].to_vec();
                    error.outputs = outputs;
                    return Err(error);
                }
            }
        }
        Ok(BackendExecution {
            outputs,
            primary_backend: output_backend,
        })
    }

    fn execute_lifecycle_existing(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
    ) -> Result<(), BackendError> {
        let (connections, _) = if operation == BackendOperation::Terminate {
            let participants = self
                .participants_for(&context.environment_id)
                .ok_or_else(|| BackendError::new("unknown Environment"))?;
            let (mut ordered, _) = self.selected(context, operation)?;
            ordered.retain(|connection| participants.contains(&connection.id));
            for id in participants.iter().rev() {
                if !ordered.iter().any(|connection| &connection.id == id) {
                    ordered.extend(
                        self.connections
                            .iter()
                            .find(|connection| &connection.id == id),
                    );
                }
            }
            (ordered, None)
        } else {
            self.selected_existing(context, operation)?
        };
        let mut completed: Vec<&BackendConnection> = Vec::new();
        let mut failure: Option<BackendError> = None;
        for connection in &connections {
            let backend = &connection.backend;
            let result = match operation {
                BackendOperation::Suspend => backend.suspend(context),
                BackendOperation::Resume => backend.resume(context),
                BackendOperation::Terminate => match backend.state(&context.environment_id) {
                    None | Some(EnvironmentState::Cleaned | EnvironmentState::Terminated) => Ok(()),
                    _ => backend.terminate(context),
                },
                BackendOperation::Promote => backend.promote(context),
                _ => unreachable!("not a lifecycle operation"),
            };
            match result {
                Ok(()) => completed.push(connection),
                Err(mut error) => {
                    if let Some(previous) = &mut failure {
                        previous.add_cleanup_failure(&connection.id, error.to_string());
                    } else {
                        error.message = format!(
                            "Backend {} failed during {operation:?}: {}",
                            connection.id, error.message
                        );
                        failure = Some(error);
                    }
                    if operation != BackendOperation::Terminate {
                        break;
                    }
                }
            }
        }
        let Some(mut error) = failure else {
            return Ok(());
        };
        if matches!(
            operation,
            BackendOperation::Suspend | BackendOperation::Resume
        ) {
            completed.reverse();
            completed.retain(|connection| {
                let rollback = if operation == BackendOperation::Suspend {
                    connection.backend.resume(context)
                } else {
                    connection.backend.suspend(context)
                };
                if let Err(rollback) = rollback {
                    error.add_cleanup_failure(
                        &connection.id,
                        format!("restore lifecycle state: {rollback}"),
                    );
                    true
                } else {
                    false
                }
            });
            completed.reverse();
        }
        error.completed = completed.iter().map(|c| c.id.clone()).collect();
        error.remaining = connections
            .iter()
            .filter(|c| !error.completed.contains(&c.id))
            .map(|c| c.id.clone())
            .collect();
        Err(error)
    }

    fn establish_ownership(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
        call: impl FnMut(&dyn Backend) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.claim_environment(context);
        let result = self.create_participants(context, operation, call);
        if result
            .as_ref()
            .is_err_and(|error| error.created_environment_id.is_none())
        {
            self.forget_environment(&context.environment_id);
        }
        result
    }

    fn create_participants(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
        call: impl FnMut(&dyn Backend) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.create_participants_inner(context, operation, true, call)
    }

    fn create_participants_inner(
        &self,
        context: &BackendContext,
        operation: BackendOperation,
        fork_eec: bool,
        mut call: impl FnMut(&dyn Backend) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let (connections, _) = self.selected(context, operation)?;
        if let Some(parent) = &context.parent_environment_id {
            let participants = self
                .participants_for(parent)
                .ok_or_else(|| BackendError::new("unknown parent Environment"))?;
            if connections.iter().any(|c| !participants.contains(&c.id)) {
                return Err(BackendError::new(
                    "child route selects a backend absent from the parent",
                ));
            }
        }
        if fork_eec {
            self.eec
                .fork(context.parent_environment_id.as_deref(), &context.environment_id)
                .map_err(|error| BackendError::new(error.to_string()))?;
        }
        let ids: Vec<_> = connections.iter().map(|c| c.id.clone()).collect();
        for (index, connection) in connections.iter().enumerate() {
            if let Err(mut error) = call(connection.backend.as_ref()) {
                if fork_eec {
                    self.eec.discard(&context.environment_id);
                }
                let mut retained = Vec::new();
                for attempted in connections[..=index].iter().rev() {
                    let state = attempted.backend.state(&context.environment_id);
                    if attempted.id == connection.id && state.is_none() {
                        continue;
                    }
                    if matches!(
                        state,
                        Some(
                            EnvironmentState::Available
                                | EnvironmentState::Suspended
                                | EnvironmentState::PartiallyAvailable
                        )
                    ) && let Err(cleanup) = attempted.backend.terminate(context)
                    {
                        error.add_cleanup_failure(&attempted.id, format!("terminate: {cleanup}"));
                    }
                    if let Err(cleanup) = attempted.backend.cleanup(context) {
                        error.add_cleanup_failure(&attempted.id, format!("cleanup: {cleanup}"));
                        retained.push(attempted.id.clone());
                    } else if attempted.backend.state(&context.environment_id).is_some() {
                        retained.push(attempted.id.clone());
                    }
                }
                retained.reverse();
                if !retained.is_empty() {
                    self.record_participants(&context.environment_id, &retained)?;
                    error.created_environment_id = Some(context.environment_id.clone());
                } else {
                    error.created_environment_id = None;
                }
                error.message = format!(
                    "Backend {} failed during {operation:?}: {}",
                    connection.id, error.message
                );
                error.completed = ids[..index].to_vec();
                error.remaining = ids[index..].to_vec();
                return Err(error);
            }
        }
        self.record_participants(&context.environment_id, &ids)
    }

    pub fn cleanup_environment(&self, context: &BackendContext) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Cleanup)?;
        let id = context.environment_id.as_str();
        let lock = self
            .lazy_environments
            .lock()
            .unwrap()
            .get(id)
            .map(|entry| Arc::clone(&entry.materialize_lock));
        if let Some(lock) = lock {
            let _guard = lock.lock().unwrap();
            let removed = self.lazy_environments.lock().unwrap().remove(id);
            if let Some(entry) = removed {
                self.release_environment_records(id);
                self.maybe_release_deferred_mark(
                    &entry.parent_environment_id,
                    entry.base_mark_id.as_deref(),
                );
                return Ok(());
            }
        }
        if self.participants_for(id).is_some() {
            self.execute_lifecycle_existing(context, BackendOperation::Terminate)?;
            self.eec.discard(id);
            self.cleanup_all(context)?;
        }
        self.release_environment_records(id);
        Ok(())
    }

    fn release_environment_records(&self, id: &str) {
        self.eec.discard(id);
        self.marks.lock().unwrap().retain(|(env, _)| env != id);
        self.deferred_release_marks
            .lock()
            .unwrap()
            .retain(|(env, _)| env != id);
        self.effect_branches.lock().unwrap().remove(id);
        self.forget_environment(id);
    }

    fn cleanup_all(&self, context: &BackendContext) -> Result<(), BackendError> {
        let participants = self
            .participants_for(&context.environment_id)
            .ok_or_else(|| {
                BackendError::new(format!(
                    "cannot clean environment {} without recorded Backend participants",
                    context.environment_id
                ))
            })?;
        let connections: Vec<_> = participants
            .iter()
            .filter_map(|id| self.connections.iter().find(|c| &c.id == id))
            .collect();
        let mut completed = Vec::new();
        let mut failed = Vec::new();
        let mut messages = Vec::new();
        // 清理必须反向执行，以先释放依赖于其他 Backend 的外层资源。
        for connection in connections.iter().rev() {
            match connection.backend.cleanup(context) {
                Ok(()) => completed.push(connection.id.clone()),
                Err(error) => {
                    failed.push(connection.id.clone());
                    messages.push(format!("{}: {}", connection.id, error.message));
                }
            }
        }
        let mut participants = self
            .participants
            .lock()
            .map_err(|_| BackendError::new("Runtime participant lock poisoned"))?;
        if let Some(ids) = participants.get_mut(&context.environment_id) {
            ids.retain(|id| {
                !completed.contains(id)
                    || connections
                        .iter()
                        .any(|c| &c.id == id && c.backend.state(&context.environment_id).is_some())
            });
            if ids.is_empty() {
                participants.remove(&context.environment_id);
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            let mut error = BackendError::new(format!(
                "Runtime cleanup partially failed: {}",
                messages.join("; ")
            ))
            .with_completed(completed);
            error.cleanup_failures = messages;
            Err(error)
        }
    }

    fn record_participants(
        &self,
        environment_id: &str,
        backend_ids: &[String],
    ) -> Result<(), BackendError> {
        let mut participants = self
            .participants
            .lock()
            .map_err(|_| BackendError::new("Runtime participant lock poisoned"))?;
        participants.insert(environment_id.to_string(), backend_ids.to_vec());
        Ok(())
    }

    fn participants_for(&self, environment_id: &str) -> Option<Vec<String>> {
        self.participants
            .lock()
            .ok()?
            .get(environment_id)
            .filter(|participants| !participants.is_empty())
            .cloned()
    }

    fn aggregate_state(&self, environment_id: &str) -> Option<EnvironmentState> {
        // 参与者缺状态也算 PartiallyAvailable，不能将其从汇总中略去。
        if let Some(participants) = self.participants_for(environment_id) {
            let mut states = Vec::with_capacity(participants.len());
            for id in &participants {
                let Some(state) = self
                    .connections
                    .iter()
                    .find(|connection| &connection.id == id)
                    .and_then(|connection| connection.backend.state(environment_id))
                else {
                    return Some(EnvironmentState::PartiallyAvailable);
                };
                states.push(state);
            }
            if states.iter().all(|state| {
                matches!(
                    state,
                    EnvironmentState::Terminated | EnvironmentState::Cleaned
                )
            }) && states.contains(&EnvironmentState::Terminated)
            {
                return Some(EnvironmentState::Terminated);
            }
            let first = states[0];
            return states
                .iter()
                .all(|state| *state == first)
                .then_some(first)
                .or(Some(EnvironmentState::PartiallyAvailable));
        }
        None
    }

    pub fn bind_effect_rules(
        &self,
        context: &BackendContext,
        branch_id: &str,
        rules: &crate::protocol::contract::DomainEffectRules,
    ) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Drain)?;
        if let Some(entry) = self
            .lazy_environments
            .lock()
            .unwrap()
            .get_mut(&context.environment_id)
        {
            entry.effect_rules = Some((branch_id.to_owned(), rules.clone()));
            self.effect_branches
                .lock()
                .unwrap()
                .insert(context.environment_id.clone(), branch_id.to_owned());
            return Ok(());
        }
        self.bind_effect_rules_materialized(context, branch_id, rules)
    }

    fn bind_effect_rules_materialized(
        &self,
        context: &BackendContext,
        branch_id: &str,
        rules: &crate::protocol::contract::DomainEffectRules,
    ) -> Result<(), BackendError> {
        let participants = self
            .participants_for(&context.environment_id)
            .ok_or_else(|| BackendError::new("unknown Environment"))?;
        for connection in &self.connections {
            if participants.contains(&connection.id) {
                connection.backend.bind_effect_rules(context, branch_id, rules)?;
            }
        }
        self.effect_branches
            .lock()
            .unwrap()
            .insert(context.environment_id.clone(), branch_id.to_owned());
        Ok(())
    }

    pub(super) fn set_net_signal_sink(&self, sink: Option<super::backends::network::NetSignalSink>) {
        for connection in &self.connections {
            connection.backend.set_net_signal_sink(sink.clone());
        }
    }

    pub(super) fn set_first_write_sink(&self, sink: Option<super::backends::filesystem::FirstWriteSink>) {
        for connection in &self.connections {
            connection.backend.set_first_write_sink(sink.clone());
        }
    }

    pub(super) fn set_fork_point_sink(&self, sink: Option<super::backends::filesystem::ForkPointSink>) {
        for connection in &self.connections {
            connection.backend.set_fork_point_sink(sink.clone());
        }
    }

    pub fn capabilities(&self) -> RuntimeCapabilities {
        let mut capabilities = super::capabilities::merged_capabilities(&self.connections);
        // The handshake is global; it may only promise interception if every
        // possible environment-operation route supports it.
        let routes: Vec<_> = std::iter::once(&self.policy.default)
            .chain(
                self.policy
                    .routes
                    .iter()
                    .filter(|route| {
                        matches!(
                            route.operation,
                            None | Some(
                                BackendOperation::EnvironmentOperation
                                    | BackendOperation::ExecuteTool
                            )
                        )
                    })
                    .map(|route| &route.backends),
            )
            .filter(|ids| !ids.is_empty())
            .collect();
        let all_routes_support = |supports: fn(&BackendConnection) -> bool| {
            !routes.is_empty() && routes.iter().all(|ids| {
                super::capabilities::route_supports(ids, &self.connections, supports)
            })
        };
        capabilities.effect_protection.fs_intercept = all_routes_support(|connection| {
            connection.backend.capabilities().effect_protection.fs_intercept
        });
        capabilities.effect_protection.net_intercept = all_routes_support(|connection| {
            connection.backend.capabilities().effect_protection.net_intercept
        });
        capabilities.effect_protection.eec = self.eec.available();
        capabilities
    }

    pub fn registry(&self) -> &BackendRegistry {
        &self.registry
    }

    pub fn materialize(&self, context: &BackendContext, resolution: crate::protocol::contract::MaterializationResolution) -> Result<FilesystemResult, BackendError> {
        self.ensure_materialized(&context.environment_id)?;
        let _control = self.control([context.environment_id.as_str()], Control::Materialize)?;
        let (connections, _) = self.selected_existing(context, BackendOperation::Materialize)?;
        let mut result = FilesystemResult::default();
        for (index, connection) in connections.iter().enumerate() {
            let publication = connection
                .backend
                .materialize(context, resolution)
                .map_err(|mut error| {
                    error.message = format!(
                        "Backend {} failed during Materialize: {}",
                        connection.id, error.message
                    );
                    error.completed = connections[..index].iter().map(|c| c.id.clone()).collect();
                    error.remaining = connections[index..].iter().map(|c| c.id.clone()).collect();
                    error
                })?;
            result.confirmation.published |= publication.confirmation.published;
            result.conflicts.extend(publication.conflicts);
            result.materialization_conflicts.extend(publication.materialization_conflicts);
            result.materialization_discarded |= publication.materialization_discarded;
        }
        Ok(result)
    }
}

fn normalize_outputs(
    backend_id: &str,
    outputs: Vec<crate::protocol::contract::BackendOutput>,
) -> Vec<crate::protocol::contract::BackendOutput> {
    outputs
        .into_iter()
        .map(|mut output| {
            if output.backend_id == "backend" {
                output.backend_id = backend_id.to_string();
            } else if output.backend_id != backend_id
                && !output.backend_id.starts_with(&format!("{backend_id}/"))
            {
                output.backend_id = format!("{backend_id}/{}", output.backend_id);
            }
            output
        })
        .collect()
}

impl BaseRuntime {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn backend_ids(&self) -> Vec<String> {
        self.connections.iter().map(|c| c.id.clone()).collect()
    }

    fn launch_fragment(
        &self,
        context: &BackendContext,
        launch: &AgentLaunch,
    ) -> Result<LaunchFragment, BackendError> {
        let (connections, _) = self.selected_existing(context, BackendOperation::Launch)?;
        let mut fragment = LaunchFragment::default();
        for connection in connections {
            merge_launch_fragment(
                &mut fragment,
                connection.backend.launch_fragment(context, launch)?,
            )?;
        }
        Ok(fragment)
    }

    fn start_environment_execution(
        &self,
        context: &BackendContext,
        launch: &AgentLaunch,
    ) -> Result<(), BackendError> {
        let (connections, _) = self.selected_existing(context, BackendOperation::Launch)?;
        for connection in connections {
            connection
                .backend
                .start_environment_execution(context, launch)?;
        }
        Ok(())
    }

    pub fn create_environment(&self, context: &BackendContext) -> Result<String, BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Exclusive)?;
        let mut context = context.clone();
        let id = super::identity::allocate(|id| self.state(id).is_some());
        context.environment_id.clone_from(&id);
        self.establish_ownership(&context, BackendOperation::Establish, |backend| {
            backend.establish(&context)
        })?;
        Ok(id)
    }

    pub fn execute(
        &self,
        context: &BackendContext,
        action: BackendAction<'_>,
        cancel: &CancelHandle,
    ) -> Result<BackendActionResult, BackendError> {
        // ToolContext is a control-plane metadata query without a tool RPC generation.
        let generation =
            (!matches!(action, BackendAction::ToolContext { .. })).then_some(context.generation);
        self.prepare_execution(&context.environment_id, || cancel.is_cancelled())?;
        let admission = self.admit_execution(context.clone(), generation, cancel)?;
        self.execute_admitted(admission, action)
    }

    pub(super) fn admit_execution(
        &self,
        mut context: BackendContext,
        generation: Option<u64>,
        cancel: &CancelHandle,
    ) -> Result<ExecutionAdmission, BackendError> {
        self.ensure_materialized(&context.environment_id)?;
        let operation = self.enter_operation().map_err(BackendError::new)?;
        let action = self
            .coordination
            .enter(&context.environment_id, generation, cancel)
            .map_err(BackendError::new)?;
        context.execution_identity = context.execution_identity.take().map(|mut identity| {
            if let Some(branch_id) = self.effect_branches.lock().unwrap().get(&context.environment_id) {
                identity.branch_id = branch_id.clone();
            }
            identity
        });
        Ok(ExecutionAdmission {
            _action: action,
            _operation: operation,
            context,
            cancel: cancel.clone(),
        })
    }

    pub(super) fn execute_admitted(
        &self,
        admission: ExecutionAdmission,
        action: BackendAction<'_>,
    ) -> Result<BackendActionResult, BackendError> {
        let context = &admission.context;
        let cancel = &admission.cancel;
        if cancel.is_cancelled() {
            return Err(BackendError::interrupted());
        }
        let operation = match action {
            BackendAction::EnvironmentOperation { .. } => BackendOperation::EnvironmentOperation,
            BackendAction::InvokeTool { .. } => BackendOperation::ExecuteTool,
            BackendAction::ToolContext { .. } => BackendOperation::ToolContext,
        };
        if operation != BackendOperation::ToolContext {
            self.ensure_available(context)?;
        }
        if operation == BackendOperation::EnvironmentOperation {
            self.execute_environment_action(context, action, cancel)
                .map(BackendActionResult::Environment)
        } else {
            self.execute_outputs(context, operation, cancel, |connection, context, cancel| {
                connection
                    .backend
                    .execute(context, action, cancel)?
                    .into_tool()
            })
            .map(BackendActionResult::Tool)
        }
    }

    pub fn cancel_environment(&self, context: &BackendContext) -> Result<u64, BackendError> {
        let id = context.environment_id.as_str();
        if self.participants_for(id).is_none() && !self.is_lazy(id) {
            return Err(BackendError::new("unknown Environment"));
        }
        let (admission, _operation) = self.control([id], Control::Cancel)?;
        if self.participants_for(id).is_none() && !self.is_lazy(id) {
            return Ok(admission.complete_cancellation(id));
        }
        if !self.is_lazy(id) {
            self.cancel_tool_writers(context)?;
        }
        Ok(admission.complete_cancellation(id))
    }

    fn cancel_tool_writers(&self, context: &BackendContext) -> Result<(), BackendError> {
        let participants = self
            .participants_for(&context.environment_id)
            .ok_or_else(|| BackendError::new("unknown Environment"))?;
        let mut failure = BackendError::new("failed to drain Environment tool writers");
        for connection in self
            .connections
            .iter()
            .rev()
            .filter(|c| participants.contains(&c.id))
        {
            if let Err(error) = connection.backend.cancel_tool_writers(context) {
                failure.add_cleanup_failure(&connection.id, error.to_string());
            }
        }
        if failure.cleanup_failures.is_empty() {
            Ok(())
        } else {
            Err(failure)
        }
    }

    fn execute_environment_action(
        &self,
        context: &BackendContext,
        action: BackendAction<'_>,
        cancel: &CancelHandle,
    ) -> Result<super::execution_wire::Message, BackendError> {
        let kind = BackendOperation::EnvironmentOperation;
        let (connections, preferred) = self.selected_existing(context, kind)?;
        let single = connections.len() == 1;
        let mut result = None;
        let mut completed = Vec::new();
        for (index, connection) in connections.iter().enumerate() {
            let execution = if cancel.is_cancelled() {
                Err(BackendError::interrupted())
            } else {
                connection
                    .backend
                    .execute(context, action, cancel)
                    .and_then(BackendActionResult::into_environment)
            };
            match execution {
                Ok(value) => {
                    completed.push(connection.id.clone());
                    if preferred
                        .as_deref()
                        .map_or(single, |id| id == connection.id)
                    {
                        result = Some(value);
                    }
                }
                Err(mut error) => {
                    error.message = format!(
                        "Backend {} failed during {kind:?}: {}",
                        connection.id, error.message
                    );
                    error.completed = completed;
                    error.remaining = connections[index..]
                        .iter()
                        .map(|backend| backend.id.clone())
                        .collect();
                    return Err(error);
                }
            }
        }
        result.ok_or_else(|| BackendError::new("ambiguous backend output"))
    }

    fn promote(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.execute_lifecycle_existing(context, BackendOperation::Promote)
    }

    fn suspend_locked(&self, context: &BackendContext) -> Result<(), BackendError> {
        if let Some(entry) = self
            .lazy_environments
            .lock()
            .unwrap()
            .get_mut(&context.environment_id)
        {
            if entry.state != EnvironmentState::Available {
                return Err(BackendError::new("Environment cannot be suspended"));
            }
            entry.state = EnvironmentState::Suspended;
            return Ok(());
        }
        self.execute_lifecycle_existing(context, BackendOperation::Suspend)
    }

    fn resume_locked(&self, context: &BackendContext) -> Result<(), BackendError> {
        if let Some(entry) = self
            .lazy_environments
            .lock()
            .unwrap()
            .get_mut(&context.environment_id)
        {
            if entry.state != EnvironmentState::Suspended {
                return Err(BackendError::new("Environment cannot be resumed"));
            }
            entry.state = EnvironmentState::Available;
            return Ok(());
        }
        self.execute_lifecycle_existing(context, BackendOperation::Resume)
    }

    pub fn suspend(&self, context: &BackendContext) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Drain)?;
        self.suspend_locked(context)
    }

    pub fn resume(&self, context: &BackendContext) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Drain)?;
        self.resume_locked(context)
    }

    pub fn terminate(&self, context: &BackendContext) -> Result<(), BackendError> {
        let _control = self.control([context.environment_id.as_str()], Control::Cleanup)?;
        if let Some(entry) = self
            .lazy_environments
            .lock()
            .unwrap()
            .get_mut(&context.environment_id)
        {
            entry.state = EnvironmentState::Terminated;
            self.eec.discard(&context.environment_id);
            return Ok(());
        }
        self.execute_lifecycle_existing(context, BackendOperation::Terminate)?;
        self.eec.discard(&context.environment_id);
        Ok(())
    }

    pub fn state(&self, environment_id: &str) -> Option<EnvironmentState> {
        if let Some(entry) = self.lazy_environments.lock().unwrap().get(environment_id) {
            return Some(entry.state);
        }
        self.aggregate_state(environment_id)
    }

    pub fn backend_states(&self, environment_id: &str) -> Vec<BackendState> {
        let Some(participants) = self.participants_for(environment_id) else {
            return Vec::new();
        };
        self.connections
            .iter()
            .filter(|c| participants.contains(&c.id))
            .map(|c| BackendState {
                backend_id: c.id.clone(),
                state: c.backend.state(environment_id),
            })
            .collect()
    }

    pub fn shutdown(&self) -> Result<(), BackendError> {
        if !self.lifecycle.close() {
            return Ok(());
        }
        self.coordination.close();
        let hosts = std::mem::take(&mut self.sessions.lock().unwrap().hosts);
        let mut host = Ok(());
        for supervisor in hosts.values() {
            if let Err(error) = supervisor.stop() {
                host = Err(error);
            }
        }
        self.lifecycle.drain();
        let environments = self.shutdown_connections();
        self.eec.shutdown();
        match (host, environments) {
            (Ok(()), result) | (result, Ok(())) => result,
            (Err(host), Err(mut environments)) => {
                environments.add_cleanup_failure("Agent host", host.to_string());
                Err(environments)
            }
        }
    }

    pub fn environments(&self) -> Vec<String> {
        let mut environments: BTreeSet<String> = self
            .lazy_environments
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for connection in &self.connections {
            environments.extend(connection.backend.environments());
        }
        environments.into_iter().collect()
    }
}
