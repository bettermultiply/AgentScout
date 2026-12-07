use super::super::*;
use super::support::{run_in_environment, temp};

#[test]
fn nested_submounts_isolate_fork_accept_and_materialize_without_host_leak() {
    let root = temp();
    let workspace = root.path().join("workspace");
    let submount = workspace.join("submount");
    fs::create_dir_all(&submount).unwrap();
    fs::write(workspace.join("parent.txt"), "host-parent").unwrap();
    fs::write(submount.join("child.txt"), "host-child").unwrap();

    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    // Configure both the parent workspace and a nested child directory as independent overlay units.
    config.isolated_paths = Some(vec![workspace.clone(), submount.clone()]);
    let backend = FilesystemBackend::new(config).unwrap();
    assert!(backend.usable, "native overlay probe failed");

    let authority = BackendContext::new("authority");
    backend.establish(&authority).unwrap();

    // Workspace-scoped selection must cover both the parent workspace and its nested submount.
    let selected = {
        let state = backend.environment().unwrap();
        let mut env = state.environments.get("authority").unwrap().clone();
        env.workspace_root = Some(workspace.clone());
        env.selected_mounts(&[PathScope::Workspace]).unwrap()
    };
    let targets: Vec<PathBuf> = selected.into_iter().map(|m| m.target).collect();
    assert!(targets.contains(&workspace), "missing parent mount: {targets:?}");
    assert!(targets.contains(&submount), "missing nested submount: {targets:?}");

    // Writes inside the sandbox must update both parent and nested submount without leaking to host.
    assert!(run_in_environment(
        &backend,
        "authority",
        &workspace,
        "set -e; test \"$(cat parent.txt)\" = host-parent; test \"$(cat submount/child.txt)\" = host-child; \
         printf auth-parent > parent.txt; printf auth-child > submount/child.txt"
    ));
    assert_eq!(fs::read_to_string(workspace.join("parent.txt")).unwrap(), "host-parent");
    assert_eq!(fs::read_to_string(submount.join("child.txt")).unwrap(), "host-child");

    // Fork a candidate branch, modify both mounts, diff, and accept back into authority.
    let mark = backend
        .mark("authority", "m1", &[PathScope::Workspace])
        .unwrap();
    backend
        .fork_from_base(
            "authority",
            "candidate",
            crate::protocol::contract::EnvironmentBase::Parent,
            Some("m1"),
        )
        .unwrap();
    assert!(run_in_environment(
        &backend,
        "candidate",
        &workspace,
        "set -e; test \"$(cat parent.txt)\" = auth-parent; test \"$(cat submount/child.txt)\" = auth-child; \
         printf cand-parent > parent.txt; printf cand-child > submount/child.txt; printf new-sub > submount/added.txt"
    ));

    let diff = backend
        .diff(
            mark.snapshot_id.as_deref().unwrap(),
            "candidate",
            &[PathScope::Workspace],
        )
        .unwrap();
    let diff_json = fs::read_to_string(diff.diff_ref.unwrap()).unwrap();
    assert!(diff_json.contains("parent.txt"), "missing parent.txt in diff: {diff_json}");
    assert!(diff_json.contains("child.txt"), "missing child.txt in diff: {diff_json}");
    assert!(diff_json.contains("added.txt"), "missing added.txt in diff: {diff_json}");

    backend.suspend(&authority).unwrap();
    let receipt = backend
        .accept_environment_state(&authority, "candidate", true, None)
        .unwrap();
    backend.resume(&authority).unwrap();
    assert!(receipt.confirmation.published);
    // Still isolated from host before authority materialization.
    assert_eq!(fs::read_to_string(workspace.join("parent.txt")).unwrap(), "host-parent");
    assert_eq!(fs::read_to_string(submount.join("child.txt")).unwrap(), "host-child");
    assert!(!submount.join("added.txt").exists());

    // Materialize authority and verify both parent and nested submount publish cleanly to host.
    backend.materialize_authority("authority").unwrap();
    assert_eq!(fs::read_to_string(workspace.join("parent.txt")).unwrap(), "cand-parent");
    assert_eq!(fs::read_to_string(submount.join("child.txt")).unwrap(), "cand-child");
    assert_eq!(fs::read_to_string(submount.join("added.txt")).unwrap(), "new-sub");

    backend.terminate(&BackendContext::new("candidate")).unwrap();
    backend.discard("candidate", &[]).unwrap();
    backend.terminate(&authority).unwrap();
    backend.cleanup(&authority).unwrap();
}
