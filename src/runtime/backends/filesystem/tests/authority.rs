use super::super::*;
use super::support::*;
use crate::protocol::contract::AgentLaunch;

#[test]
fn state_directory_is_hidden_inside_sandbox() {
    let root = temp();
    let base = root.path().join("base");
    fs::create_dir_all(&base).unwrap();
    let backend = new_overlay_backend(root.path());
    backend.establish(&BackendContext::new("root")).unwrap();
    let state = root.path().join("state");
    let script = format!(
        "test -z \"$(ls -A '{}' 2>/dev/null)\" &&              ! test -e '{}/environments' &&              ! test -e '{}/metadata' &&              ! test -e '{}/snapshots' &&              ! (cd '{}' && touch escape) &&              test -z \"$(ls -A '{}/../state' 2>/dev/null)\" &&              test -z \"$(ls -A /proc/self/root{} 2>/dev/null)\"",
        state.display(),
        state.display(),
        state.display(),
        state.display(),
        state.display(),
        state.display(),
        state.display(),
    );
    assert!(
        run_in_environment(&backend, "root", &base, &script),
        "state directory was visible or writable inside the sandbox"
    );
    backend.terminate(&BackendContext::new("root")).unwrap();
    backend.cleanup(&BackendContext::new("root")).unwrap();
}

#[test]
fn overlapping_state_directory_is_rejected_by_default() {
    let root = temp();
    let state = root.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let mut config = FilesystemConfig::new(&state);
    config.isolated_paths = Some(vec![root.path().to_path_buf()]);
    let backend = FilesystemBackend::new(config).unwrap();
    let overlaps = backend.state_overlap_mounts();
    if overlaps.is_empty() && !backend.usable {
        eprintln!(
            "skipping overlapping_state_directory_is_rejected_by_default: no isolatable host mount overlaps {} in unprivileged container",
            state.display()
        );
        return;
    }
    assert!(!overlaps.is_empty());
    let error = backend
        .establish(&BackendContext::new("root"))
        .expect_err("overlapping state directory must be rejected by default");
    let state_path = backend.config.state_directory.display().to_string();
    assert!(
        error.message.contains(&state_path),
        "error did not name the state directory {}: {}",
        state_path,
        error.message
    );
    for mount in &overlaps {
        let mount_path = mount.display().to_string();
        assert!(
            error.message.contains(&mount_path),
            "error did not name the conflicting mount {}: {}",
            mount_path,
            error.message
        );
    }
    assert!(
        error.message.contains("outside the isolated mounts"),
        "error did not suggest moving the state directory: {}",
        error.message
    );
    assert!(
        !backend.paths("root").exists(),
        "rejected establish must not create the environment root"
    );
    assert!(
        !backend.lock().unwrap().environments.contains_key("root"),
        "rejected establish must not register an environment"
    );
    assert!(
        !state.join("environments/root").exists(),
        "rejected establish must not create mount upper directories"
    );
}

#[test]
#[ignore = "requires privileged btrfs/mount environment"]
fn default_config_starts_when_state_directory_is_outside_isolated_mounts() {
    let workspace_root = btrfs_temp();
    let base = workspace_root.path().join("base");
    fs::create_dir_all(&base).unwrap();
    let probe = FilesystemBackend::new(overlapping_state_config(
        workspace_root.path().join("probe-state"),
    ))
    .unwrap();
    let isolated = probe.overlayable_mounts();
    drop(probe);
    let state = tempdir_outside_mounts(&base, &isolated)
        .expect("requires a writable mount outside the isolated mounts");
    let backend =
        FilesystemBackend::new(FilesystemConfig::new(state.path().join("state"))).unwrap();
    assert!(
        backend.state_overlap_mounts().is_empty(),
        "chosen state layout must not overlap: {:?}",
        backend.state_overlap_mounts()
    );
    backend.establish(&BackendContext::new("root")).unwrap();
    let workspace_mount = mount_for(&backend, "root", &base);
    let launch = AgentLaunch {
        command: "/bin/true".into(),
        args: Vec::new(),
        cwd: base.clone(),
        log: base.join("agent.log"),
        instance_id: None,
        env: BTreeMap::new(),
    };
    let context = BackendContext {
        environment_id: "root".into(),
        ..BackendContext::default()
    };
    let fragment = backend
        .launch_fragment(&context, &launch)
        .expect("default config must start with a non-overlapping state directory");
    assert!(
        fragment.mounts.iter().any(|entry| matches!(
            entry,
            MountEntry::Overlay { target, .. } if target == &workspace_mount.target
        )),
        "launch fragment must overlay the workspace mount"
    );
    backend.terminate(&BackendContext::new("root")).unwrap();
    backend.cleanup(&BackendContext::new("root")).unwrap();
}

#[test]
fn home_cache_and_config_writes_stay_in_home_upper() {
    let root = temp();
    let workspace = root.path().join("workspace");
    let home = root.path().join("home");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&home).unwrap();
    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.isolated_paths = Some(vec![workspace.clone(), home.clone()]);
    let backend = FilesystemBackend::new(config).unwrap();
    let context = BackendContext::new("root");
    backend.establish(&context).unwrap();
    let env = BTreeMap::from([("HOME".to_owned(), home.display().to_string())]);
    assert!(run_in_environment_with_env(
        &backend,
        "root",
        &workspace,
        r#"set -e; mkdir -p "$HOME/.cache" "$HOME/.config"
            echo cache > "$HOME/.cache/test"; echo config > "$HOME/.config/test""#,
        env.clone(),
    ));
    assert!(run_in_environment_with_env(
        &backend,
        "root",
        &workspace,
        r#"test "$(cat "$HOME/.cache/test")" = cache && test "$(cat "$HOME/.config/test")" = config"#,
        env,
    ));
    assert!(!home.join(".cache").exists());
    assert!(!home.join(".config").exists());
    backend.terminate(&context).unwrap();
    backend.cleanup(&context).unwrap();
}
