use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_ENVIRONMENT: AtomicU64 = AtomicU64::new(1);

pub(super) fn allocate(exists: impl Fn(&str) -> bool) -> String {
    loop {
        let sequence = NEXT_ENVIRONMENT.fetch_add(1, Ordering::Relaxed);
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let identity = format!("env-{:x}-{epoch:x}-{sequence:x}", std::process::id());
        if !exists(&identity) {
            return identity;
        }
    }
}
