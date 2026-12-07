use ascout::control_plane::gateway::runtime::{ControlSession, Runtime};
use ascout::protocol::contract::{EnvironmentState, Operation, ResultStatus};
use ascout::protocol::endpoint::Listener;
use ascout::runtime::backend::{Backend, BackendContext, BackendError};
use ascout::runtime::{BaseRuntime, proxy::RuntimeProxy};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

#[derive(Default)]
struct MemoryBackend(Mutex<HashMap<String, EnvironmentState>>);

impl Backend for MemoryBackend {
    fn establish(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.resume(context)
    }
    fn branch(&self, context: &BackendContext, _: &str, _: &str) -> Result<(), BackendError> {
        self.establish(context)
    }
    fn suspend(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.0
            .lock()
            .unwrap()
            .insert(context.environment_id.clone(), EnvironmentState::Suspended);
        Ok(())
    }
    fn resume(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.0
            .lock()
            .unwrap()
            .insert(context.environment_id.clone(), EnvironmentState::Available);
        Ok(())
    }
    fn terminate(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.0
            .lock()
            .unwrap()
            .insert(context.environment_id.clone(), EnvironmentState::Terminated);
        Ok(())
    }
    fn cleanup(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.0.lock().unwrap().remove(&context.environment_id);
        Ok(())
    }
    fn state(&self, id: &str) -> Option<EnvironmentState> {
        self.0.lock().unwrap().get(id).copied()
    }
    fn environments(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

#[test]
fn concurrent_control_sessions_own_and_clean_only_their_environments() {
    let directory = tempfile::tempdir().unwrap();
    let endpoint = format!("unix://{}", directory.path().join("runtime.sock").display());
    let listener = Listener::bind(&endpoint).unwrap();
    let backend = Arc::new(MemoryBackend::default());
    let runtime = Arc::new(BaseRuntime::new("fixture", backend.clone()));
    let proxy = Arc::new(RuntimeProxy {
        adapter_instance: "shared-fixture".into(),
        registry: Arc::default(),
        runtime: runtime.clone(),
    });
    let connect = || {
        let session = ControlSession::connect(&endpoint).unwrap();
        let stream = listener.accept().unwrap();
        let proxy = proxy.clone();
        let worker = thread::spawn(move || proxy.serve(stream));
        session.wait_for_hello(Duration::from_secs(5)).unwrap();
        (session, worker)
    };
    let (a, worker_a) = connect();
    let (b, worker_b) = connect();
    let establish = |session: &ControlSession| {
        let result = session.establish(vec![]).unwrap();
        assert_eq!(
            result.status,
            ResultStatus::Completed,
            "{:?}",
            result.reason
        );
        result.environment_id
    };
    let env_a = establish(&a);
    let env_b = establish(&b);
    assert_ne!(env_a, env_b);
    let rejected = a.call(&env_b, Operation::SuspendEnvironment).unwrap();
    assert_eq!(rejected.status, ResultStatus::Failed);
    assert_eq!(
        rejected.reason.as_deref(),
        Some("Environment does not belong to this control session")
    );
    assert_eq!(backend.state(&env_b), Some(EnvironmentState::Available));

    a.shutdown().unwrap();
    worker_a.join().unwrap().unwrap();
    assert_eq!(backend.environments(), vec![env_b.clone()]);
    let suspended = b.call(&env_b, Operation::SuspendEnvironment).unwrap();
    assert_eq!(
        suspended.status,
        ResultStatus::Completed,
        "{:?}",
        suspended.reason
    );
    assert_eq!(backend.state(&env_b), Some(EnvironmentState::Suspended));

    b.shutdown().unwrap();
    worker_b.join().unwrap().unwrap();
    assert!(backend.environments().is_empty());
    runtime.shutdown().unwrap();
}
