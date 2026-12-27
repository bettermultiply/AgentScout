use super::*;
use std::{fs, path::PathBuf};

// Files stand in for overlay contents; the real Runtime controls environment
// identity, suspension, promotion and cleanup. This backend cannot merge.
struct IsolatedFiles {
    root: PathBuf,
    states: Mutex<HashMap<String, EnvironmentState>>,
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
        let child_context = BackendContext { environment_id:child.into(), ..context.clone() };
        self.establish(&child_context)?;
        for file in fs::read_dir(self.root.join(parent)).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), self.root.join(child).join(file.file_name())).unwrap();
        }
        Ok(())
    }

    fn supports_state_transfer(&self) -> bool { true }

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
    let backend = Arc::new(IsolatedFiles { root:temp.path().into(), states:Mutex::default() });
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
