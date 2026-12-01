use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Condvar, Mutex};

use super::backend::CancelHandle;

#[derive(Default)]
pub(super) struct Coordination {
    state: Mutex<State>,
    drained: Condvar,
}

#[derive(Default)]
struct State {
    closed: bool,
    next_action: u64,
    environments: HashMap<String, Environment>,
}

#[derive(Default)]
struct Environment {
    generation: u64,
    cancellation_pending: bool,
    cancelling: bool,
    control: Option<Control>,
    actions: HashMap<u64, CancelHandle>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Exclusive,
    Materialize,
    Drain,
    Cleanup,
    Cancel,
}

impl State {
    fn release_idle(&mut self, id: &str) {
        let environment = &self.environments[id];
        if environment.generation == 0
            && environment.control.is_none()
            && environment.actions.is_empty()
        {
            self.environments.remove(id);
        }
    }
}

impl Coordination {
    pub(super) fn enter(
        self: &Arc<Self>,
        id: &str,
        generation: Option<u64>,
        cancel: &CancelHandle,
    ) -> Result<ActionAdmission, &'static str> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("Runtime is shutting down");
        }
        let environment = state.environments.get(id);
        if generation
            .is_some_and(|generation| generation != environment.map_or(0, |env| env.generation))
            || environment.is_some_and(|env| {
                env.cancellation_pending
                    || env.control.is_some_and(|control| {
                        control != Control::Exclusive || generation.is_none()
                    })
            })
        {
            return Err(
                "Environment execution generation is cancelled or cancellation is in progress",
            );
        }
        let action = state.next_action;
        state.next_action += 1;
        state
            .environments
            .entry(id.to_owned())
            .or_default()
            .actions
            .insert(action, cancel.clone());
        Ok(ActionAdmission {
            coordination: self.clone(),
            environment: id.to_owned(),
            action,
        })
    }

    pub(super) fn control<'a>(
        &'a self,
        environments: impl IntoIterator<Item = &'a str>,
        control: Control,
    ) -> Result<ControlAdmission<'a>, &'static str> {
        let environments: BTreeSet<_> = environments.into_iter().collect();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("Runtime is shutting down");
        }
        if environments.iter().any(|id| {
            state.environments.get(*id).is_some_and(|env| {
                env.cancelling
                    || env.control.is_some_and(|held| !(held == Control::Materialize && control == Control::Cancel))
                    || (env.cancellation_pending && control == Control::Drain)
            })
        }) {
            return Err("environment execution is already gated");
        }
        for id in &environments {
            let env = state.environments.entry((*id).to_owned()).or_default();
            if control == Control::Cancel {
                // A resident writer can hold materialization in its drain step.
                // Keep that gate intact while cancellation stops the writer.
                env.cancelling = true;
                if !env.cancellation_pending {
                    env.generation += 1;
                    env.cancellation_pending = true;
                }
            } else {
                env.control = Some(control);
            }
            if matches!(control, Control::Cleanup | Control::Cancel) {
                for cancel in env.actions.values() {
                    cancel.cancel();
                }
            }
        }
        if control != Control::Exclusive {
            drop(
                self.drained
                    .wait_while(state, |state| {
                        environments
                            .iter()
                            .any(|id| !state.environments[*id].actions.is_empty())
                    })
                    .unwrap(),
            );
        }
        Ok(ControlAdmission {
            coordination: self,
            environments,
            control,
        })
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        for env in state.environments.values() {
            for cancel in env.actions.values() {
                cancel.cancel();
            }
        }
    }
}

pub(super) struct ActionAdmission {
    coordination: Arc<Coordination>,
    environment: String,
    action: u64,
}

impl Drop for ActionAdmission {
    fn drop(&mut self) {
        let mut state = self.coordination.state.lock().unwrap();
        let environment = state.environments.get_mut(&self.environment).unwrap();
        environment.actions.remove(&self.action);
        if environment.actions.is_empty() {
            self.coordination.drained.notify_all();
        }
        state.release_idle(&self.environment);
    }
}

pub(super) struct ControlAdmission<'a> {
    coordination: &'a Coordination,
    environments: BTreeSet<&'a str>,
    control: Control,
}

impl ControlAdmission<'_> {
    pub(super) fn complete_cancellation(&self, id: &str) -> u64 {
        let mut state = self.coordination.state.lock().unwrap();
        let environment = state.environments.get_mut(id).unwrap();
        environment.cancellation_pending = false;
        environment.generation
    }
}

impl Drop for ControlAdmission<'_> {
    fn drop(&mut self) {
        let mut state = self.coordination.state.lock().unwrap();
        for id in &self.environments {
            let environment = state.environments.get_mut(*id).unwrap();
            if self.control == Control::Cancel {
                environment.cancelling = false;
            } else {
                environment.control = None;
            }
            state.release_idle(id);
        }
    }
}
