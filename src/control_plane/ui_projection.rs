use super::{
    ledger::LedgerReader,
    observation::{ObservationContent, ObservationEvent, StateEventSet},
    system_log::SystemLog,
};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct UiProjection {
    reader: LedgerReader,
    cache: Arc<Mutex<Vec<ObservationEvent>>>,
    log: Option<SystemLog>,
}

impl UiProjection {
    pub fn new(reader: LedgerReader) -> Self {
        Self {
            reader,
            cache: Default::default(),
            log: None,
        }
    }
    pub fn with_log(mut self, log: SystemLog) -> Self {
        self.log = Some(log);
        self
    }
    pub fn sequence(&self) -> u64 {
        self.reader.sequence()
    }
    pub fn connected(&self) -> bool {
        self.reader.connected()
    }
    pub fn latest_run_status(&self) -> Option<(bool, bool)> {
        let mut cache = self.cache.lock().unwrap();
        let after = cache.last().map(|e| e.sequence).unwrap_or(0);
        if self.reader.sequence() > after
            && let Ok(more) = self.reader.read_saved_after(after)
        {
            cache.extend(more);
        }
        cache.iter().rev().find_map(|event| match &event.content {
            ObservationContent::RunStatus { ready, running, .. } => Some((*ready, *running)),
            _ => None,
        })
    }
    pub fn warnings(&self) -> Vec<String> {
        self.log
            .as_ref()
            .map(SystemLog::warnings)
            .unwrap_or_default()
    }
    pub fn state_event_set(&self) -> StateEventSet {
        let mut cache = self.cache.lock().unwrap();
        let after = cache.last().map(|e| e.sequence).unwrap_or(0);
        if self.reader.sequence() > after {
            cache.extend(
                self.reader
                    .read_saved_after(after)
                    .expect("cannot read saved Ledger observations"),
            );
        }
        StateEventSet::new(cache.last().map(|e| e.sequence).unwrap_or(0), cache.clone())
    }
    pub fn events_after(&self, sequence: u64) -> Result<Vec<ObservationEvent>, String> {
        self.reader.events_after(sequence)
    }
    pub fn wake_readers(&self) {
        self.reader.wake_readers();
    }
    pub(crate) fn events_after_until(
        &self,
        sequence: u64,
        stopped: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<ObservationEvent>, String> {
        self.reader.events_after_until(sequence, stopped)
    }
}
