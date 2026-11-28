
use crate::protocol::contract::{
    EnvironmentState, OperationRequest, OperationResult, ResultStatus,
};

pub(super) fn result(
    request: &OperationRequest,
    status: ResultStatus,
    environment_state: Option<EnvironmentState>,
    can_accept_operations: bool,
) -> OperationResult {
    OperationResult {
        request_id: request.request_id.clone(),
        environment_id: request.environment_id.clone(),
        execution_access: None,
        status,
        environment_state,
        can_accept_operations,
        follow_up: Vec::new(),
        resources: Vec::new(),
        remaining: Vec::new(),
        backend_states: Vec::new(),
        outputs: Vec::new(),
        reason: None,
        output: None,
        filesystem: None,
    }
}

pub(super) fn can_accept(state: Option<EnvironmentState>) -> bool {
    matches!(
        state,
        Some(EnvironmentState::Available | EnvironmentState::Suspended)
    )
}
