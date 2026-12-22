use super::*;

fn redirect_plan(host: &Path, authority: &Path, t0: Timestamp) -> Plan {
    let source = PathBuf::from("old");
    let destination = PathBuf::from("new");
    let mut plan = Plan {
        root: open_root(host).unwrap(),
        authority: open_root(authority).unwrap(),
        backing_layers: Vec::new(),
        reflink_enabled: AtomicBool::new(true),
        target: host.to_owned(),
        entries: BTreeMap::new(),
        redirects: vec![Redirect {
            source: source.clone(),
            destination: destination.clone(),
            observed: Vec::new(),
        }],
        conflicts: BTreeMap::new(),
        t0,
        directories: Mutex::default(),
        links: Mutex::default(),
    };
    plan.select(&source, false, None).unwrap();
    plan.select(&destination, true, None).unwrap();
    plan
}

#[test]
fn overwrite_redirect_uses_current_source_with_sandbox_changes() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let source = host.path().join("old");
    let destination = host.path().join("new");
    let view = authority.path().join("new");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir_all(view.join("nested")).unwrap();
    fs::write(source.join("nested/modified"), "original").unwrap();
    fs::write(source.join("deleted"), "original").unwrap();
    let t0 = generation_start().unwrap();
    fs::write(source.join("nested/modified"), "host edit").unwrap();
    fs::write(source.join("added"), "host addition").unwrap();
    fs::remove_file(source.join("deleted")).unwrap();
    // Model the merged Authority view with live lower files and a sandbox addition.
    for path in ["nested/modified", "added"] {
        fs::hard_link(source.join(path), view.join(path)).unwrap();
    }
    fs::write(source.join("overridden"), "host edit").unwrap();
    fs::write(view.join("overridden"), "sandbox replacement").unwrap();
    fs::write(view.join("sandbox"), "sandbox edit").unwrap();

    let mut plan = redirect_plan(host.path(), authority.path(), t0);
    plan.check().unwrap();
    let (reason, overwritable) = &plan.conflicts[Path::new("old")];
    assert!(*overwritable);
    assert!(reason.contains(&source.display().to_string()));
    assert!(reason.contains(&destination.display().to_string()));
    plan.apply().unwrap();

    assert!(!source.exists());
    for (path, contents) in [
        ("nested/modified", "host edit"),
        ("added", "host addition"),
        ("overridden", "sandbox replacement"),
        ("sandbox", "sandbox edit"),
    ] {
        assert_eq!(
            fs::read_to_string(destination.join(path)).unwrap(),
            contents
        );
    }
    assert!(!destination.join("deleted").exists());
}

#[test]
fn redirect_rejects_an_unavailable_source_and_races_after_check() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let source = host.path().join("old");
    fs::create_dir(authority.path().join("new")).unwrap();
    let t0 = generation_start().unwrap();
    let assert_unavailable = || {
        let mut plan = redirect_plan(host.path(), authority.path(), t0);
        plan.check().unwrap();
        let (reason, overwritable) = &plan.conflicts[Path::new("old")];
        assert!(!*overwritable);
        assert_eq!(
            reason,
            "redirect source disappeared or is no longer a directory"
        );
        plan.skip_conflicts();
        plan.apply().unwrap();
    };
    assert_unavailable();
    fs::write(&source, "file").unwrap();
    assert_unavailable();
    fs::remove_file(&source).unwrap();

    // The sandbox can recreate the old directory after moving it. In that case
    // source-side selection can leave descendants outside the writeback entries.
    fs::create_dir(authority.path().join("old")).unwrap();
    fs::create_dir_all(source.join("nested")).unwrap();
    let mut plan = redirect_plan(host.path(), authority.path(), t0);
    assert!(!plan.entries.contains_key(Path::new("old/nested")));
    plan.check().unwrap();
    generation_start().unwrap();
    fs::write(source.join("nested/late"), "racing addition").unwrap();
    let failure = plan.apply().unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("host changed during writeback")
    );
    assert!(!host.path().join("new").exists());
    assert!(source.join("nested/late").exists());
}
