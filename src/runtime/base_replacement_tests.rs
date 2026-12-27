use super::*;
use std::{fs, path::PathBuf};

// Files stand in for overlay contents; the real Runtime controls environment
// identity, suspension, promotion and cleanup. This backend cannot merge.
struct IsolatedFiles {
    root: PathBuf,
    states: Mutex<HashMap<String, EnvironmentState>>,
    suspended_fork: Option<(std::sync::mpsc::SyncSender<()>, Arc<std::sync::Barrier>)>,
}

impl IsolatedFiles {
    fn set(&self, context: &BackendContext, state: EnvironmentState) {
        self.states.lock().unwrap().insert(context.environment_id.clone(), state);
    }
}

impl Backend for IsolatedFiles {
    fn establish(&self, context: &BackendContext) -> Result<(), BackendError> {
        fs::create_dir(self.root.join(&context.environment_id)).unwrap();
        self.set(context, EnvironmentState::Available);
        Ok(())
    }

    fn branch(&self, context: &BackendContext, parent: &str, child: &str) -> Result<(), BackendError> {
        if self.state(parent) == Some(EnvironmentState::Suspended)
            && let Some((entered, release)) = &self.suspended_fork
        {
            entered.send(()).unwrap();
            release.wait();
        }
        let child_context = BackendContext { environment_id:child.into(), ..context.clone() };
        self.establish(&child_context)?;
        for file in fs::read_dir(self.root.join(parent)).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), self.root.join(child).join(file.file_name())).unwrap();
        }
        Ok(())
    }

    fn supports_state_transfer(&self) -> bool { true }

    fn drain_acceptance(&self, _: &BackendContext) -> Result<(), BackendError> { Ok(()) }

    fn accept_state(&self, _: &BackendContext, _: &str, full: bool, _: Option<&crate::protocol::contract::PartSelection>) -> Result<FilesystemResult, BackendError> {
        assert!(full);
        Ok(FilesystemResult { acceptance: Some(crate::protocol::contract::Acceptance::Full), ..Default::default() })
    }

    fn suspend(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.set(context, EnvironmentState::Suspended);
        Ok(())
    }

    fn resume(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.set(context, EnvironmentState::Available);
        Ok(())
    }

    fn terminate(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.set(context, EnvironmentState::Terminated);
        Ok(())
    }

    fn cleanup(&self, context: &BackendContext) -> Result<(), BackendError> {
        fs::remove_dir_all(self.root.join(&context.environment_id)).unwrap();
        self.states.lock().unwrap().remove(&context.environment_id);
        Ok(())
    }

    fn materialize(&self, context: &BackendContext, _: crate::protocol::contract::MaterializationResolution) -> Result<FilesystemResult, BackendError> {
        let workspace = self.root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        for file in fs::read_dir(self.root.join(&context.environment_id)).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), workspace.join(file.file_name())).unwrap();
        }
        let mut result = FilesystemResult::default();
        result.confirmation.published = true;
        Ok(result)
    }

    fn state(&self, id: &str) -> Option<EnvironmentState> {
        self.states.lock().unwrap().get(id).copied()
    }

    fn environments(&self) -> Vec<String> {
        self.states.lock().unwrap().keys().cloned().collect()
    }
}

#[test]
fn replacement_selects_whole_environment_and_discards_loser_files() {
    let temp = tempfile::tempdir().unwrap();
    let backend = Arc::new(IsolatedFiles { root:temp.path().into(), states:Mutex::default(), suspended_fork:None });
    let run = BaseRuntime::with_policy("test", vec![BackendConnection::new("files", backend).unwrap()], BackendPolicy::single("files")).unwrap();
    let authority_id = run.create_environment(&BackendContext::new("")).unwrap();
    let authority = BackendContext::new(&authority_id);
    fs::write(temp.path().join(&authority_id).join("base"), "fork baseline").unwrap();
    let candidate = run.branch_environment(&authority, None, false).unwrap();
    fs::write(temp.path().join(&authority_id).join("A"), "unfinished authority edit").unwrap();
    fs::write(temp.path().join(&candidate).join("B"), "verified candidate edit").unwrap();
    assert!(run.accept_environment(&authority, &candidate, true, None, true, true).is_err());
    run.suspend(&authority).unwrap();
    let (winner, receipt) = run.accept_environment(&authority, &candidate, true, None, true, true).unwrap();
    assert_eq!(receipt.acceptance, Some(crate::protocol::contract::Acceptance::Full));
    assert_eq!(winner, candidate);
    assert_eq!(run.state(&authority_id), Some(EnvironmentState::Suspended));
    run.cleanup_environment(&authority).unwrap();
    assert!(!temp.path().join(&authority_id).exists());
    let result = run.materialize(&BackendContext::new(winner), crate::protocol::contract::MaterializationResolution::Check).unwrap();
    assert!(result.confirmation.published);
    let workspace = temp.path().join("workspace");
    assert_eq!(fs::read_to_string(workspace.join("base")).unwrap(), "fork baseline");
    assert_eq!(fs::read_to_string(workspace.join("B")).unwrap(), "verified candidate edit");
    assert!(!workspace.join("A").exists());
}

#[test]
fn ordinary_promotion_allows_partial_acceptance_before_lazy_tool_materializes() {
    use crate::protocol::contract::{Acceptance, PartResult, PartSelection};
    use std::{sync::{Barrier, mpsc}, time::Duration};

    let temp = tempfile::tempdir().unwrap();
    let (entered, fork_started) = mpsc::sync_channel(1);
    let release = Arc::new(Barrier::new(2));
    let backend = Arc::new(IsolatedFiles {
        root: temp.path().into(), states: Mutex::default(), suspended_fork: Some((entered, release.clone())),
    });
    let run = BaseRuntime::with_policy("test", vec![BackendConnection::new("files", backend).unwrap()], BackendPolicy::single("files")).unwrap();
    let target = BackendContext::new(run.create_environment(&BackendContext::new("")).unwrap());
    let winner = run.branch_environment(&target, None, false).unwrap();
    run.suspend(&target).unwrap();
    assert_eq!(run.accept_environment(&target, &winner, true, None, false, true).unwrap().0, target.environment_id);
    run.resume(&target).unwrap();

    let source = run.branch_environment(&target, None, false).unwrap();
    let child = BackendContext::new(run.branch_environment(&target, None, true).unwrap());
    let part = PartSelection { results: vec![PartResult { id: "read".into(), files: vec![] }] };
    run.suspend(&target).unwrap();
    let (accept, resume, entered_backend) = std::thread::scope(|scope| {
        let child = &child;
        let run = &run;
        let (begin, wait) = mpsc::sync_channel(0);
        let tool = scope.spawn(move || {
            begin.send(()).unwrap();
            run.prepare_execution(&child.environment_id, || false)?;
            run.admit_execution(child.clone(), Some(0), &CancelHandle::default())
        });
        wait.recv().unwrap();
        let entered_backend = fork_started.recv_timeout(Duration::from_millis(300)).is_ok();
        let accept = run.accept_environment(&target, &source, false, Some(&part), false, true);
        let resume = run.resume(&target);
        if entered_backend { release.wait(); }
        drop(tool.join().unwrap().unwrap());
        (accept, resume, entered_backend)
    });
    assert!(accept.is_ok() && resume.is_ok(), "accept={accept:?}; resume={resume:?}");
    assert!(!entered_backend, "backend fork ran with a suspended parent");
    assert_eq!(accept.unwrap().1.acceptance, Some(Acceptance::PartResults { results: vec!["read".into()] }));
    resume.unwrap();
    assert_eq!(run.state(&child.environment_id), Some(EnvironmentState::Available));
    assert_eq!(run.state(&target.environment_id), Some(EnvironmentState::Available));

    run.suspend(&target).unwrap();
    assert!(run.accept_environment(&target, "missing", false, Some(&part), false, true).is_err());
    run.resume(&target).unwrap();
    drop(run.admit_execution(target.clone(), Some(0), &CancelHandle::default()).unwrap());
    run.suspend(&child).unwrap();
    run.resume(&child).unwrap();
}
