use super::super::*;
use super::support::ScratchDir;

#[test]
fn materialize_final_view_permissions_types_and_retry() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = ScratchDir::new("/var/tmp", "materialize-").unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("file"), "before").unwrap();
    fs::write(workspace.join("untouched"), "keep").unwrap();
    fs::create_dir(workspace.join("deleted")).unwrap();
    fs::write(workspace.join("deleted/child"), "delete").unwrap();
    fs::create_dir(workspace.join("directory")).unwrap();
    fs::write(workspace.join("directory/kept"), "keep").unwrap();
    let original = fs::metadata(workspace.join("file")).unwrap();
    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.isolated_paths = Some(vec![workspace.clone()]);
    let backend = FilesystemBackend::new(config).unwrap();
    backend.establish(&BackendContext::new("authority")).unwrap();
    let script = format!(
        "printf after > '{0}/file'; chmod 600 '{0}/file'; chmod 700 '{0}/directory'; rm -r '{0}/deleted'; mkdir '{0}/new'; echo nested > '{0}/new/child'; ln -s file '{0}/link'",
        workspace.display()
    );
    let output = backend
        .run_test_command(
            &BackendContext::new("authority"),
            &["/bin/sh".into(), "-ec".into(), script],
            &CancelHandle::default(),
        )
        .unwrap();
    assert_eq!(output.exit_code, 0, "{}", output.stderr);
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("child"), "safe").unwrap();
    symlink(&outside, workspace.join("new")).unwrap();
    backend.materialize_authority("authority").unwrap();
    assert_eq!(fs::read_to_string(workspace.join("file")).unwrap(), "after");
    assert_eq!(
        fs::metadata(workspace.join("file"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(workspace.join("file")).unwrap().mtime_nsec(),
        original.mtime_nsec()
    );
    assert_eq!(fs::read_to_string(outside.join("child")).unwrap(), "safe");
    assert_eq!(
        fs::read_to_string(workspace.join("new/child")).unwrap(),
        "nested\n"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("directory/kept")).unwrap(),
        "keep"
    );
    assert!(!workspace.join("deleted").exists());
    assert_eq!(
        fs::read_link(workspace.join("link")).unwrap(),
        PathBuf::from("file")
    );
    assert_eq!(
        fs::read_to_string(workspace.join("untouched")).unwrap(),
        "keep"
    );
}

#[test]
fn materialize_resets_unpublished_overlay_with_nested_workspace() {
    let root = ScratchDir::new("/var/tmp", "materialize-unpublished-").unwrap();
    let home = root.path().join("home");
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(home.join("cache"), "host").unwrap();
    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.isolated_paths = Some(vec![home.clone(), workspace.clone()]);
    config.unpublished_targets.insert(home.clone());
    let backend = FilesystemBackend::new(config).unwrap();
    backend.establish(&BackendContext::new("authority")).unwrap();
    backend.establish(&BackendContext::new("other")).unwrap();
    let run = |id, script| {
        let output = backend
            .run_test_command(
                &BackendContext::new(id),
                &[
                    "/bin/sh".into(),
                    "-ec".into(),
                    script,
                    "_".into(),
                    home.display().to_string(),
                ],
                &CancelHandle::default(),
            )
            .unwrap();
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
    };
    // Export rejects FIFOs. An unpublished mount must skip export altogether.
    run("authority", r#"test "$(cat "$1/cache")" = host; echo branch > "$1/cache"; mkfifo "$1/fifo"; echo published > "$1/workspace/result""#.into());
    run("authority", r#"test "$(cat "$1/cache")" = branch; test -p "$1/fifo""#.into());
    run("other", r#"test "$(cat "$1/cache")" = host; test ! -e "$1/fifo"; test ! -e "$1/workspace/result""#.into());

    backend.materialize_authority("authority").unwrap();
    assert_eq!(fs::read_to_string(workspace.join("result")).unwrap(), "published\n");
    assert_eq!(fs::read_to_string(home.join("cache")).unwrap(), "host");
    assert!(!home.join("fifo").exists());
    run("authority", r#"test "$(cat "$1/cache")" = host; test ! -e "$1/fifo""#.into());
}

#[test]
fn materialize_partial_retry_skips_completed_opaque_directory() {
    use std::os::unix::fs::symlink;
    let root = ScratchDir::new("/var/tmp", "materialize-").unwrap();
    let view = root.path().join("view");
    let host = root.path().join("host");
    let package = root.path().join("package");
    fs::create_dir_all(view.join("a")).unwrap();
    fs::create_dir_all(host.join("a")).unwrap();
    fs::create_dir(&package).unwrap();
    for index in 0..4_000 {
        fs::write(view.join(format!("a/{index:04}")), "small").unwrap();
    }
    fs::write(view.join("a/file"), "new").unwrap();
    fs::write(host.join("a/old"), "old").unwrap();
    // The last node fails after the 4,000 small files have been published.
    symlink("new", view.join("a/z")).unwrap();
    symlink("old", host.join("a/z")).unwrap();
    let start = std::time::Instant::now();
    super::super::materialize::export(&view, &package, BTreeMap::from([("a".into(), true)])).unwrap();
    assert!(super::super::materialize::publish(&host, &package).is_err());
    assert!(!host.join("a/old").exists());
    fs::write(host.join("a/after-success"), "keep").unwrap();
    fs::write(host.join("a/0000"), "host edit").unwrap();
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(package.join("receipts.jsonl"))
        .unwrap()
        .write_all(br#"["path", "a/z""#)
        .unwrap();
    fs::remove_file(host.join("a/z")).unwrap();
    super::super::materialize::publish(&host, &package).unwrap();
    eprintln!("4,000-file export, publication and retry: {:?}", start.elapsed());
    super::super::materialize::publish(&host, &package).unwrap();
    assert_eq!(fs::read_to_string(host.join("a/0000")).unwrap(), "host edit");
    assert_eq!(fs::read_to_string(host.join("a/3999")).unwrap(), "small");
    assert_eq!(fs::read_to_string(host.join("a/file")).unwrap(), "new");
    assert_eq!(
        fs::read_to_string(host.join("a/after-success")).unwrap(),
        "keep"
    );
    assert_eq!(fs::read_link(host.join("a/z")).unwrap(), PathBuf::from("new"));
}

#[test]
fn materialize_changes_unreadable_directory_mode_and_retries_without_following_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = ScratchDir::new("/var/tmp", "materialize-permission-").unwrap();
    let host = root.path().join("host");
    let package = root.path().join("package");
    let outside = root.path().join("outside");
    for path in [&host, &package, &outside] {
        fs::create_dir(path).unwrap();
    }
    fs::create_dir(host.join("restricted")).unwrap();
    fs::set_permissions(host.join("restricted"), fs::Permissions::from_mode(0o300)).unwrap();
    fs::create_dir(outside.join("restricted")).unwrap();
    fs::set_permissions(
        outside.join("restricted"),
        fs::Permissions::from_mode(0o300),
    )
    .unwrap();
    symlink(&outside, host.join("zlink")).unwrap();
    fs::write(package.join("nodes.json"), r#"{"restricted":{"kind":"directory","mode":493,"subtree":false},"zlink":{"kind":"directory","mode":493,"subtree":false}}"#).unwrap();
    fs::write(package.join("root.json"), r#"{"mode":493}"#).unwrap();
    fs::write(
        package.join("receipts.json"),
        r#"{"paths":["zlink"],"modes":[],"published":false}"#,
    )
    .unwrap();
    assert!(super::super::materialize::publish(&host, &package).is_err(),
        "symlink must remain a rejected directory boundary");
    assert_eq!(
        fs::metadata(host.join("restricted"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "failure occurs after restricted mode receipt"
    );
    let receipts = fs::read_to_string(package.join("receipts.jsonl")).unwrap();
    assert!(
        receipts.lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()
                == serde_json::json!(["mode", "restricted"])
        }),
        "completed directory mode is receipted"
    );
    fs::remove_file(host.join("zlink")).unwrap();
    fs::remove_file(package.join("nodes.json")).unwrap();
    fs::write(
        package.join("nodes.json"),
        r#"{"restricted":{"kind":"directory","mode":493,"subtree":false}}"#,
    )
    .unwrap();
    super::super::materialize::publish(&host, &package).unwrap();
    assert_eq!(
        fs::metadata(host.join("restricted"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(outside.join("restricted"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o300
    );
}

#[test]
fn materialize_writes_through_unreadable_parent_without_changing_its_mode_on_failure() {
    use std::os::unix::fs::PermissionsExt;
    let root = ScratchDir::new("/var/tmp", "materialize-permission-").unwrap();
    let host = root.path().join("host");
    let package = root.path().join("package");
    fs::create_dir_all(host.join("restricted")).unwrap();
    fs::create_dir_all(package.join("data")).unwrap();
    fs::write(package.join("data/0"), "branch data").unwrap();
    fs::set_permissions(&host, fs::Permissions::from_mode(0o300)).unwrap();
    fs::set_permissions(host.join("restricted"), fs::Permissions::from_mode(0o300)).unwrap();
    fs::write(package.join("nodes.json"), r#"{"restricted":{"kind":"directory","mode":192,"subtree":false},"restricted/file":{"kind":"file","mode":384,"data":"0"},"restricted/z":{"kind":"file","mode":384,"data":"missing"}}"#).unwrap();
    fs::write(package.join("root.json"), r#"{"mode":192}"#).unwrap();
    assert!(super::super::materialize::publish(&host, &package).is_err());
    assert_eq!(
        fs::read_to_string(host.join("restricted/file")).unwrap(),
        "branch data"
    );
    for path in [&host, &host.join("restricted")] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o300
        );
    }
    fs::write(host.join("restricted/file"), "host after receipt").unwrap();
    fs::write(package.join("data/missing"), "retry").unwrap();
    super::super::materialize::publish(&host, &package).unwrap();
    assert_eq!(
        fs::read_to_string(host.join("restricted/file")).unwrap(),
        "host after receipt"
    );
    assert_eq!(
        fs::read_to_string(host.join("restricted/z")).unwrap(),
        "retry"
    );
    assert_eq!(
        fs::metadata(&host).unwrap().permissions().mode() & 0o777,
        0o300
    );
    // Restore only the test fixture so TempDir can remove it.
    fs::set_permissions(&host, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(host.join("restricted"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn candidate_continues_after_parent_cleanup_and_publishes_without_old_delta_replay() {
    let root = ScratchDir::new("/var/tmp", "materialize-candidate-").unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.fork_flatten_entry_limit = 0;
    config.isolated_paths = Some(vec![workspace.clone()]);
    let backend = FilesystemBackend::new(config).unwrap();
    backend.establish(&BackendContext::new("parent")).unwrap();
    let run = |id: &str, script: &str| {
        let result = backend
            .run_test_command(
                &BackendContext::new(id),
                &[
                    "sh".into(),
                    "-ec".into(),
                    format!("cd '{}'; {script}", workspace.display()),
                ],
                &CancelHandle::default(),
            )
            .unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        result.stdout
    };
    run("parent", "echo inherited > a");
    backend.fork("parent", "candidate", &[]).unwrap();
    run("candidate", "echo candidate > b");
    backend.terminate(&BackendContext::new("parent")).unwrap();
    backend.cleanup(&BackendContext::new("parent")).unwrap();
    assert_eq!(
        run("candidate", "cat a; echo continued >> b"),
        "inherited\n"
    );
    backend.materialize_authority("candidate").unwrap();
    assert_eq!(
        fs::read_to_string(workspace.join("b")).unwrap(),
        "candidate\ncontinued\n"
    );
    fs::write(workspace.join("a"), "host next task").unwrap();
    assert_eq!(run("candidate", "cat a; echo next > c"), "host next task");
    backend.materialize_authority("candidate").unwrap();
    assert_eq!(
        fs::read_to_string(workspace.join("a")).unwrap(),
        "host next task"
    );
}
