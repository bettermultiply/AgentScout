
pub(in crate::runtime::backends::filesystem::tests) use super::super::scratch_dir::ScratchDir;
use super::super::*;
use crate::protocol::contract::AgentLaunch;
use crate::runtime::backends::filesystem::mounts::real_writable_mounts;

pub(super) fn temp() -> ScratchDir {
    ScratchDir::new(std::env::temp_dir(), "ascout-fs-test-").expect("tempdir")
}

pub(super) fn btrfs_temp() -> ScratchDir {
    ScratchDir::new("/var/tmp", "ascout-fs-test-").expect("tempdir under /var/tmp")
}

pub(super) fn separate_state_tempdir(workspace: &Path) -> Option<ScratchDir> {
    tempdir_outside_mounts(workspace, &[])
}

pub(super) fn overlapping_state_config(state: impl Into<PathBuf>) -> FilesystemConfig {
    let mut config = FilesystemConfig::new(state);
    config.allow_overlapping_state_directory = true;
    config
}

pub(super) fn tempdir_outside_mounts(
    workspace: &Path,
    isolated: &[PathBuf],
) -> Option<ScratchDir> {
    for target in real_writable_mounts() {
        if workspace.starts_with(&target) || isolated.iter().any(|mount| mount == &target) {
            continue;
        }
        if let Ok(directory) = ScratchDir::new(&target, "ascout-state-") {
            return Some(directory);
        }
    }
    None
}

pub(super) fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

pub(super) fn set_test_xattr(path: &Path, name: &str, value: &[u8]) {
    set_xattr(path, name, value).unwrap();
}

pub(super) fn new_backend(root: &Path) -> FilesystemBackend {
    let backend = FilesystemBackend::new(overlapping_state_config(root.join("state"))).unwrap();
    assert!(
        backend.usable,
        "bubblewrap overlay probe failed; filesystem tests require a working sandbox"
    );
    backend
}

pub(super) fn new_overlay_backend(root: &Path) -> FilesystemBackend {
    let mut config = overlapping_state_config(root.join("state"));
    config.force_overlay = true;
    let backend = FilesystemBackend::new(config).unwrap();
    assert!(backend.usable, "bubblewrap overlay probe failed");
    assert_eq!(backend.mechanism(), FilesystemMechanism::Overlay);
    backend
}

pub(super) fn layout_backend(
    workspace: &Path,
    flatten_entry_limit: usize,
) -> Option<(ScratchDir, FilesystemBackend)> {
    let state = separate_state_tempdir(workspace)?;
    let mut config = FilesystemConfig::new(state.path().join("state"));
    config.force_overlay = true;
    config.allow_overlapping_state_directory = true;
    config.fork_flatten_entry_limit = flatten_entry_limit;
    let backend = FilesystemBackend::new(config).unwrap();
    assert!(backend.usable, "bubblewrap overlay probe failed");
    assert_eq!(backend.mechanism(), FilesystemMechanism::Overlay);
    Some((state, backend))
}

pub(super) fn mount_for(
    backend: &FilesystemBackend,
    environment_id: &str,
    path: &Path,
) -> MountUnit {
    let state = backend.lock().unwrap();
    state.environments[environment_id]
        .mount_for_path(path)
        .cloned()
        .unwrap_or_else(|| {
            panic!(
                "no mount unit for {} in environment {}: {:?}",
                path.display(),
                environment_id,
                state.environments[environment_id]
                    .mounts
                    .keys()
                    .collect::<Vec<_>>()
            )
        })
}

pub(super) fn upper_at(backend: &FilesystemBackend, environment_id: &str, path: &Path) -> PathBuf {
    let mount = mount_for(backend, environment_id, path);
    let relative = path.strip_prefix(&mount.target).unwrap_or_else(|_| {
        panic!(
            "{} is not below mount {}",
            path.display(),
            mount.target.display()
        )
    });
    mount.upper.join(relative)
}

pub(super) fn dir_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Ignore only expected parent directory entries from the upper scan or btrfs send.
fn ancestor_directories(mount: &Path, file: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let mut current = file.parent();
    while let Some(directory) = current {
        if directory == mount || !directory.starts_with(mount) {
            break;
        }
        directories.push(directory.to_path_buf());
        current = directory.parent();
    }
    directories
}

pub(super) fn layout_diff_accept_scenario(
    backend: &FilesystemBackend,
    base: &Path,
    flatten_entry_limit: usize,
) {
    assert!(
        flatten_entry_limit == 0 || flatten_entry_limit == usize::MAX,
        "layout scenario only defines the two forced layouts, got {flatten_entry_limit}"
    );
    let expect_chain = flatten_entry_limit == 0;
    let layout_name = if expect_chain { "Chain" } else { "Flatten" };
    let keep = base.join("keep");
    let remove = base.join("remove");
    let newfile = base.join("newfile");

    write_upper(backend, "root", &keep, "base-keep");
    write_upper(backend, "root", &remove, "base-remove");
    let parent = mount_for(backend, "root", base);
    assert!(
        parent.lower.is_empty(),
        "root environment must start without lower layers: {:?}",
        parent.lower
    );

    backend.fork("root", "child", &[]).unwrap();
    let child = mount_for(backend, "child", base);
    if expect_chain {
        assert_eq!(
            child.lower.len(),
            parent.lower.len() + 1,
            "Chain layout must add exactly one snapshot layer to the child lower chain: parent={:?} child={:?}",
            parent.lower,
            child.lower
        );
        assert_eq!(
            &child.lower[..parent.lower.len()],
            &parent.lower[..],
            "Chain layout must keep the parent lower chain as a prefix"
        );
        assert!(
            dir_is_empty(&child.upper),
            "Chain layout must start the child upper empty: {}",
            child.upper.display()
        );
    } else {
        assert_eq!(
            child.lower, parent.lower,
            "Flatten layout must not add a layer to the child lower chain"
        );
        assert!(
            upper_at(backend, "child", &keep).exists(),
            "Flatten layout must copy the parent upper into the child upper: {}",
            keep.display()
        );
        assert!(
            upper_at(backend, "child", &remove).exists(),
            "Flatten layout must copy the parent upper into the child upper: {}",
            remove.display()
        );
    }

    let base_id = FilesystemBackend::base_snapshot_id_for_child("child");
    let layer_path = {
        let state = backend.lock().unwrap();
        state.snapshots[&base_id].path.clone()
    };
    let child_root = backend.paths("child");

    assert!(
        run_in_environment(
            backend,
            "child",
            base,
            "test -f keep && test -f remove && \
                 printf modified > keep && rm -f remove && printf new > newfile"
        ),
        "child process could not exercise the {layout_name} layout (limit={flatten_entry_limit})"
    );

    let diff = backend.diff(&base_id, "child", &[]).unwrap();
    let document: DiffDocument =
        serde_json::from_slice(&fs::read(diff.diff_ref.unwrap()).unwrap()).unwrap();
    let changes: BTreeSet<(String, String)> = document
        .changes
        .iter()
        .map(|change| (change.path.clone(), change.kind.clone()))
        .collect();
    let expected: BTreeSet<(String, String)> = [
        (keep.display().to_string(), "change".to_string()),
        (remove.display().to_string(), "delete".to_string()),
        (newfile.display().to_string(), "change".to_string()),
    ]
    .into_iter()
    .collect();
    let mut expected = expected;
    if expect_chain || backend.mechanism() == FilesystemMechanism::Btrfs {
        for file in [&keep, &remove, &newfile] {
            expected.extend(
                ancestor_directories(&child.target, file)
                    .into_iter()
                    .map(|directory| (directory.display().to_string(), "change".to_string())),
            );
        }
    }
    assert_eq!(
        changes, expected,
        "diff must report exactly the child's file and parent-directory changes for limit={flatten_entry_limit}"
    );
    assert_eq!(
        document.changes.len(),
        expected.len(),
        "duplicate diff entries"
    );
    assert!(
        document
            .changes
            .iter()
            .all(|change| change.old_path.is_none())
    );

    backend.suspend(&BackendContext::new("root")).unwrap();
    let accepted = backend
        .accept(&base_id, "child", "root", &[], None, None)
        .unwrap();
    assert!(
        accepted.conflicts.is_empty(),
        "layout scenario accept reported conflicts: {:?}",
        accepted.conflicts
    );
    assert!(accepted.confirmation.published);
    backend.resume(&BackendContext::new("root")).unwrap();
    assert!(
        run_in_environment(
            backend,
            "root",
            base,
            "test \"$(cat keep)\" = modified && test ! -e remove && \
                 test \"$(cat newfile)\" = new"
        ),
        "accepted child changes are not visible in the root real view"
    );

    backend.terminate(&BackendContext::new("child")).unwrap();
    backend.discard("child", &[]).unwrap();
    wait_until_for(|| !child_root.exists() && !layer_path.exists(), 1500);
    assert!(
        !child_root.exists(),
        "discard left child data at {}",
        child_root.display()
    );
    assert!(
        !layer_path.exists(),
        "discard left the snapshot layer at {}",
        layer_path.display()
    );

    backend.terminate(&BackendContext::new("root")).unwrap();
    let root_root = backend.paths("root");
    backend.discard("root", &[]).unwrap();
    wait_until_for(
        || !root_root.exists() && trash_is_empty(&backend.trash_root()),
        1500,
    );
    assert!(
        !root_root.exists(),
        "discard left root data at {}",
        root_root.display()
    );
    assert!(
        trash_is_empty(&backend.trash_root()),
        "cleanup left retired subvolumes/entries in {}",
        backend.trash_root().display()
    );
    assert!(
        dir_is_empty(&backend.environments_root()),
        "cleanup left environment data in {}",
        backend.environments_root().display()
    );
    assert!(
        dir_is_empty(&backend.snapshots_root()),
        "cleanup left snapshot data in {}",
        backend.snapshots_root().display()
    );
    assert!(
        dir_is_empty(&backend.layers_root()),
        "cleanup left snapshot layers in {}",
        backend.layers_root().display()
    );
}

pub(super) fn mixed_generations_scenario(backend: &FilesystemBackend, base: &Path) {
    let keep = base.join("keep");
    let remove = base.join("remove");
    let newfile = base.join("newfile");
    write_upper(backend, "root", &keep, "base-keep");
    write_upper(backend, "root", &remove, "base-remove");
    for index in 0..40 {
        write_upper(
            backend,
            "root",
            &base.join(format!("filler-{index}")),
            "filler",
        );
    }

    backend.fork("root", "child1", &[]).unwrap();
    let child1 = mount_for(backend, "child1", base);
    assert_eq!(
        child1.lower.len(),
        1,
        "large root upper must chain: child1 lower={:?}",
        child1.lower
    );
    assert!(
        dir_is_empty(&child1.upper),
        "chained child1 upper must start empty"
    );
    write_upper(backend, "child1", &base.join("child1-only"), "child1-only");

    backend.fork("child1", "grandchild", &[]).unwrap();
    let grandchild = mount_for(backend, "grandchild", base);
    assert_eq!(
        grandchild.lower, child1.lower,
        "small child1 upper must flatten without adding a layer"
    );
    assert!(
        upper_at(backend, "grandchild", &base.join("child1-only")).exists(),
        "flattened grandchild upper must carry child1's own write"
    );
    assert!(
        !upper_at(backend, "grandchild", &keep).exists(),
        "root files must come from the inherited lower layer, not the flattened upper"
    );

    assert!(
        run_in_environment(
            backend,
            "grandchild",
            base,
            "test -f keep && test -f remove && test -f child1-only && \
                 printf modified > keep && rm -f remove && printf new > newfile"
        ),
        "grandchild did not see the mixed Chain + Flatten view"
    );

    let base_id = FilesystemBackend::base_snapshot_id_for_child("grandchild");
    let grandchild_root = backend.paths("grandchild");
    let diff = backend.diff(&base_id, "grandchild", &[]).unwrap();
    let document: DiffDocument =
        serde_json::from_slice(&fs::read(diff.diff_ref.unwrap()).unwrap()).unwrap();
    let changes: BTreeSet<(String, String)> = document
        .changes
        .iter()
        .map(|change| (change.path.clone(), change.kind.clone()))
        .collect();
    let expected: BTreeSet<(String, String)> = [
        (keep.display().to_string(), "change".to_string()),
        (remove.display().to_string(), "delete".to_string()),
        (newfile.display().to_string(), "change".to_string()),
    ]
    .into_iter()
    .collect();
    let mut expected = expected;
    if backend.mechanism() == FilesystemMechanism::Btrfs {
        for file in [&keep, &remove, &newfile] {
            expected.extend(
                ancestor_directories(&grandchild.target, file)
                    .into_iter()
                    .map(|directory| (directory.display().to_string(), "change".to_string())),
            );
        }
    }
    assert_eq!(
        changes, expected,
        "mixed-layout diff must report exactly the grandchild's file and parent-directory changes"
    );
    assert_eq!(
        document.changes.len(),
        expected.len(),
        "duplicate diff entries"
    );
    assert!(
        document
            .changes
            .iter()
            .all(|change| change.old_path.is_none())
    );

    backend.suspend(&BackendContext::new("child1")).unwrap();
    let accepted = backend
        .accept(&base_id, "grandchild", "child1", &[], None, None)
        .unwrap();
    assert!(accepted.conflicts.is_empty(), "{:?}", accepted.conflicts);
    assert!(accepted.confirmation.published);
    backend.resume(&BackendContext::new("child1")).unwrap();
    assert!(
        run_in_environment(
            backend,
            "child1",
            base,
            "test \"$(cat keep)\" = modified && test ! -e remove && \
                 test \"$(cat newfile)\" = new && test -f child1-only"
        ),
        "accepted changes are not visible in child1"
    );
    assert!(
        run_in_environment(
            backend,
            "root",
            base,
            "test \"$(cat keep)\" = base-keep && test -f remove && test ! -e newfile"
        ),
        "accept into child1 changed the parent root view"
    );

    backend.terminate(&BackendContext::new("grandchild")).unwrap();
    backend.discard("grandchild", &[]).unwrap();
    backend.terminate(&BackendContext::new("child1")).unwrap();
    backend.discard("child1", &[]).unwrap();
    backend.terminate(&BackendContext::new("root")).unwrap();
    backend.discard("root", &[]).unwrap();
    wait_until_for(
        || !grandchild_root.exists() && trash_is_empty(&backend.trash_root()),
        1500,
    );
    assert!(!grandchild_root.exists(), "discard left grandchild data");
    assert!(
        trash_is_empty(&backend.trash_root()),
        "cleanup left retired subvolumes/entries in {}",
        backend.trash_root().display()
    );
    assert!(
        dir_is_empty(&backend.environments_root()),
        "cleanup left environment data in {}",
        backend.environments_root().display()
    );
    assert!(
        dir_is_empty(&backend.snapshots_root()),
        "cleanup left snapshot data in {}",
        backend.snapshots_root().display()
    );
}

pub(super) fn write_upper(
    backend: &FilesystemBackend,
    environment_id: &str,
    path: &Path,
    content: &str,
) {
    let target = upper_at(backend, environment_id, path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(target, content).unwrap();
}

pub(super) fn read_upper_layer_at(
    backend: &FilesystemBackend,
    environment_id: &str,
    directory: &Path,
) -> View {
    let target = upper_at(backend, environment_id, directory);
    read_layer(&target).unwrap_or_default()
}

pub(super) struct RunningCommand {
    process: process::Processes,
    command: thread::JoinHandle<bool>,
}

impl std::ops::Deref for RunningCommand {
    type Target = process::Processes;

    fn deref(&self) -> &Self::Target {
        &self.process
    }
}

impl RunningCommand {
    pub(super) fn is_finished(&self) -> bool {
        self.command.is_finished()
    }

    pub(super) fn wait(self) -> bool {
        self.command.join().unwrap()
    }
}

pub(super) fn spawn_in_environment(
    backend: &FilesystemBackend,
    environment_id: &str,
    cwd: &Path,
    script: &str,
) -> (RunningCommand, u32, u64) {
    spawn_holder_command(backend, environment_id, cwd, script, BTreeMap::new(), process::Processes::new())
}

pub(super) fn spawn_holder_command(
    backend: &FilesystemBackend,
    environment_id: &str,
    cwd: &Path,
    script: &str,
    env: BTreeMap<String, String>,
    process: process::Processes,
) -> (RunningCommand, u32, u64) {
    use std::os::fd::AsRawFd;
    let launch = AgentLaunch {
        command: "/bin/bash".into(),
        args: Vec::new(),
        cwd: cwd.to_path_buf(),
        log: cwd.join("agent.log"),
        instance_id: None,
        env: BTreeMap::new(),
    };
    let context = BackendContext::new(environment_id);
    let fragment = backend.holder_fragment(&context, &launch).unwrap();
    process.launch_holder(&context, &fragment).unwrap();
    let handle = process.process_handle(environment_id).unwrap();
    let (directory, _) = fragment.holder_bind.unwrap();
    let directory = fs::File::open(directory).unwrap();
    let mut socket = std::os::unix::net::UnixStream::connect(format!("/proc/self/fd/{}/cmd.sock", directory.as_raw_fd())).unwrap();
    let request: crate::runtime::execution_wire::Message = serde_json::json!({
        "op": "exec", "command": script, "cwd": fragment.chdir, "env": env,
    }).into();
    request.write(&mut socket).unwrap();
    let command = thread::spawn(move || {
        let result = crate::runtime::execution_wire::operation_result(&socket, &socket, &CancelHandle::default());
        match result {
            Ok(result) if result.meta["exit_code"] == 0 => true,
            Ok(result) => { eprintln!("sandbox command failed: {}", result.meta); false }
            Err(failure) => { eprintln!("sandbox command failed: {failure}"); false }
        }
    });
    (RunningCommand { process, command }, handle.inner_pid, handle.mount_namespace)
}

pub(super) fn run_in_environment(
    backend: &FilesystemBackend,
    environment_id: &str,
    cwd: &Path,
    script: &str,
) -> bool {
    run_in_environment_with_env(backend, environment_id, cwd, script, BTreeMap::new())
}

pub(super) fn run_in_environment_with_env(
    backend: &FilesystemBackend,
    environment_id: &str,
    cwd: &Path,
    script: &str,
    env: BTreeMap<String, String>,
) -> bool {
    spawn_holder_command(backend, environment_id, cwd, script, env, process::Processes::new()).0.wait()
}

pub(super) fn priv_enabled() -> bool {
    std::env::var("ASCOUT_PRIV_TESTS").ok().as_deref() == Some("1")
}

pub(super) fn priv_state_root() -> PathBuf {
    std::env::var_os("ASCOUT_PRIV_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/tmp"))
}

/// A separate workspace mount keeps privileged tests on Chain. Require an explicit path.
pub(super) fn priv_workspace_root() -> PathBuf {
    std::env::var_os("ASCOUT_PRIV_WORKSPACE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            panic!(
                "ASCOUT_PRIV_TESTS=1 requires ASCOUT_PRIV_WORKSPACE_DIR to name an existing writable \
                     directory on a mount different from ASCOUT_PRIV_STATE_DIR"
            )
        })
}

pub(super) fn trash_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

pub(super) fn wait_removed(path: &Path) {
    wait_until(|| !path_exists(path));
    assert!(
        !path_exists(path),
        "path was not removed: {}",
        path.display()
    );
}

pub(super) fn wait_until(condition: impl FnMut() -> bool) {
    wait_until_for(condition, 500);
}

pub(super) fn wait_until_for(mut condition: impl FnMut() -> bool, attempts: usize) {
    for _ in 0..attempts {
        if condition() {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(condition(), "condition was not met in time");
}
