
use super::*;
use crate::protocol::contract::*;
use std::thread;
use std::time::Duration;

impl Shared {
    pub(super) fn start_state_watcher(self: Arc<Self>) -> thread::JoinHandle<()> {
        let shared = Arc::downgrade(&self);
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(100));
                let Some(adapter) = shared.upgrade() else {
                    break;
                };
                if adapter.runtime.is_closing() {
                    break;
                }
                for environment_id in adapter
                    .session_id
                    .into_iter()
                    .flat_map(|id| adapter.runtime.session_environments(id))
                {
                    let Some(current) = adapter.runtime.state(&environment_id) else {
                        continue;
                    };
                    let mut known = adapter.known.lock().unwrap();
                    if !adapter
                        .runtime
                        .owns_environment(adapter.session_id, &environment_id)
                    {
                        continue;
                    }
                    let previous = known.get(&environment_id).copied();
                    match previous {
                        None => {
                            known.insert(environment_id, current);
                        }
                        Some(previous) if previous == current || previous == EnvironmentState::Cleaned => {}
                        Some(previous) => {
                            known.insert(environment_id.clone(), current);
                            let reason = if current == EnvironmentState::Terminated {
                                "environment stopped unexpectedly"
                            } else {
                                "environment state changed"
                            };
                            let event = Event {
                                environment_id,
                                request_id: None,
                                payload: EventPayload::EnvironmentStateChanged {
                                    previous: Some(previous),
                                    current,
                                    reason: reason.to_string(),
                                },
                            };
                            let _ = adapter.out.send(AdapterMessage::Event(event));
                        }
                    }
                }
            }
        })
    }
}
