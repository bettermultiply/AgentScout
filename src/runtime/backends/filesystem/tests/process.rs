
use super::super::*;
use super::support::*;

/// Fixed marker consumed by scripts/priv-check.sh.
fn report_freeze(process: &crate::runtime::backends::filesystem::process::Processes, test: &str) {
    eprintln!(
        "ASCOUT_FREEZE_MECHANISM={} test={test}",
        process.freeze_mechanism().as_str()
    );
}

#[test]
fn process_freeze_thaw_stops_and_resumes_writer() {
    let root = temp();
    let base = root.path().join("base");
    fs::create_dir_all(&base).unwrap();
    let backend = new_overlay_backend(root.path());
    backend.establish(&BackendContext::new("root")).unwrap();
    let (process, _, _) = spawn_in_environment(
        &backend,
        "root",
        &base,
        "i=0; while :; do i=$((i+1)); printf '%s\n' $i > counter.tmp && mv counter.tmp counter; sleep 0.02; done",
    );
    let counter = upper_at(&backend, "root", &base.join("counter"));
    wait_until_for(|| counter.exists(), 3000);
    report_freeze(&process, "process_freeze_thaw_stops_and_resumes_writer");
    eprintln!("freeze mechanism: {}", process.freeze_mechanism().as_str());
    process.freeze("root").unwrap();
    let frozen = fs::read_to_string(&counter).unwrap();
    thread::sleep(std::time::Duration::from_millis(150));
    let still = fs::read_to_string(&counter).unwrap();
    assert_eq!(frozen, still, "frozen process kept writing");
    process.thaw("root").unwrap();
    wait_until_for(
        || fs::read_to_string(&counter).ok().as_deref() != Some(still.as_str()),
        3000,
    );
    let resumed = fs::read_to_string(&counter).unwrap();
    assert_ne!(still, resumed, "thawed process did not resume");
    process.stop("root").unwrap();
    process.cleanup("root").unwrap();
    backend.terminate(&BackendContext::new("root")).unwrap();
    backend.cleanup(&BackendContext::new("root")).unwrap();
}

#[test]
fn process_group_fallback_freezes_and_reports_mechanism() {
    let root = temp();
    let base = root.path().join("base");
    fs::create_dir_all(&base).unwrap();
    let backend = new_overlay_backend(root.path());
    backend.establish(&BackendContext::new("root")).unwrap();
    let process = process::Processes::new_process_group();
    assert_eq!(process.freeze_mechanism(), process::FreezeMechanism::ProcessGroup);
    report_freeze(&process, "process_group_fallback_freezes_and_reports_mechanism");
    let (process, _, _) = spawn_holder_command(
        &backend, "root", &base,
        "i=0; while :; do i=$((i+1)); printf '%s\n' $i > counter.tmp && mv counter.tmp counter; sleep 0.02; done",
        BTreeMap::new(), process,
    );
    let counter = upper_at(&backend, "root", &base.join("counter"));
    wait_until_for(|| counter.exists(), 3000);
    process.freeze("root").unwrap();
    let frozen = fs::read_to_string(&counter).unwrap();
    thread::sleep(std::time::Duration::from_millis(150));
    let still = fs::read_to_string(&counter).unwrap();
    assert_eq!(frozen, still);
    process.thaw("root").unwrap();
    wait_until_for(
        || fs::read_to_string(&counter).ok().as_deref() != Some(still.as_str()),
        3000,
    );
    assert_ne!(still, fs::read_to_string(&counter).unwrap());
    process.stop("root").unwrap();
    process.cleanup("root").unwrap();
    backend.terminate(&BackendContext::new("root")).unwrap();
    backend.cleanup(&BackendContext::new("root")).unwrap();
}
