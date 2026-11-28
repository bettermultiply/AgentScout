
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
pub(super) struct Lifecycle {
    state: Mutex<State>,
    drained: Condvar,
}

#[derive(Default)]
struct State {
    closed: bool,
    active: usize,
}

impl Lifecycle {
    pub(super) fn enter(self: &Arc<Self>) -> Result<OperationGuard, &'static str> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("Runtime is shutting down");
        }
        state.active += 1;
        Ok(OperationGuard(self.clone()))
    }

    pub(super) fn close(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        !std::mem::replace(&mut state.closed, true)
    }

    pub(super) fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    pub(super) fn drain(&self) {
        drop(self.drained
            .wait_while(self.state.lock().unwrap(), |state| state.active != 0)
            .unwrap());
    }
}

pub(super) struct OperationGuard(Arc<Lifecycle>);

impl Drop for OperationGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.active -= 1;
        if state.active == 0 {
            self.0.drained.notify_all();
        }
    }
}
