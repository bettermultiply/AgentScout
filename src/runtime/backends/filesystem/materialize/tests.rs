use super::*;

fn redirect_plan(host: &Path, authority: &Path, t0: Timestamp) -> Plan {
    let source = PathBuf::from("old");
    let destination = PathBuf::from("new");
    let mut plan = test_plan(host, authority, t0);
    plan.redirects.push(Redirect {
        source: source.clone(),
        destination: destination.clone(),
        observed: Vec::new(),
    });
    plan.select(&source, false, None).unwrap();
    plan.select(&destination, true, None).unwrap();
    plan
}

fn test_plan(host: &Path, authority: &Path, t0: Timestamp) -> Plan {
    Plan {
        root: open_root(host).unwrap(),
        authority: open_root(authority).unwrap(),
        backing_layers: Vec::new(),
        reflink_enabled: AtomicBool::new(true),
        target: host.to_owned(),
        entries: BTreeMap::new(),
        redirects: Vec::new(),
        conflicts: BTreeMap::new(),
        t0,
        directories: Mutex::default(),
        links: Mutex::default(),
    }
}

#[test]
fn new_file_writeback_ignores_unrelated_sibling_changes() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let path = Path::new("new");
    let unrelated = host.path().join("unrelated");
    fs::write(authority.path().join(path), "sandbox").unwrap();
    let mut plan = test_plan(host.path(), authority.path(), generation_start().unwrap());
    fs::write(&unrelated, "host").unwrap();
    plan.select(path, false, None).unwrap();
    plan.check().unwrap();
    assert!(plan.conflicts.is_empty(), "{:?}", plan.conflicts);

    // Exercise the commit-time parent check as well as the preflight check.
    generation_start().unwrap();
    fs::remove_file(&unrelated).unwrap();
    plan.apply().unwrap();
    assert_eq!(fs::read(host.path().join(path)).unwrap(), b"sandbox");
}

#[test]
fn same_path_edit_and_origin_deletion_conflict_in_preflight() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    for path in ["edited", "deleted"] {
        fs::write(host.path().join(path), "original").unwrap();
        fs::write(authority.path().join(path), "sandbox").unwrap();
    }
    let mut plan = test_plan(host.path(), authority.path(), generation_start().unwrap());
    fs::write(host.path().join("edited"), "host edit").unwrap();
    fs::remove_file(host.path().join("deleted")).unwrap();
    for path in ["edited", "deleted"] {
        plan.select(Path::new(path), false, Some(b"host".to_vec()))
            .unwrap();
    }
    plan.check().unwrap();
    assert_eq!(
        plan.conflicts[Path::new("edited")],
        ("host path changed since the task began".into(), true)
    );
    assert_eq!(
        plan.conflicts[Path::new("deleted")],
        ("host deleted or moved the original path".into(), true)
    );
}

#[test]
fn new_file_writeback_rejects_a_destination_created_after_preflight() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let path = Path::new("new");
    fs::write(authority.path().join(path), "sandbox").unwrap();
    let mut plan = test_plan(host.path(), authority.path(), generation_start().unwrap());
    plan.select(path, false, None).unwrap();
    plan.check().unwrap();
    assert!(plan.conflicts.is_empty());

    fs::write(host.path().join(path), "host").unwrap();
    let failure = plan.apply().unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("host changed during writeback")
    );
    assert_eq!(fs::read(host.path().join(path)).unwrap(), b"host");
}

#[test]
fn new_file_writeback_rejects_a_replaced_parent() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let path = Path::new("parent/new");
    fs::create_dir(host.path().join("parent")).unwrap();
    fs::create_dir(authority.path().join("parent")).unwrap();
    fs::write(authority.path().join(path), "sandbox").unwrap();
    let mut plan = test_plan(host.path(), authority.path(), generation_start().unwrap());
    plan.select(path, false, None).unwrap();
    plan.check().unwrap();
    assert!(plan.conflicts.is_empty());

    fs::rename(host.path().join("parent"), host.path().join("old")).unwrap();
    fs::create_dir(host.path().join("parent")).unwrap();
    let failure = plan.apply().unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("host changed during writeback")
    );
    assert!(!host.path().join(path).exists());
    assert!(!host.path().join("old/new").exists());
}

#[test]
fn staged_creation_rejects_a_destination_created_after_commit_check() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let path = Path::new("new");
    fs::write(authority.path().join(path), "sandbox").unwrap();
    let staged = authority.path().join(path);
    let target = host.path().join(path);
    let mut plan = test_plan(host.path(), authority.path(), generation_start().unwrap());
    plan.select(path, false, None).unwrap();
    plan.check().unwrap();

    let entry = &plan.entries[path];
    let result = plan.commit(path, entry.observed.as_ref(), |dir| {
        fs::write(&target, "host").unwrap();
        plan.publish_staged(dir, path, entry, &staged)
    });
    assert!(result.is_err());
    assert_eq!(fs::read(target).unwrap(), b"host");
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

#[test]
fn copy_up_across_layers_preserves_host_origin_only() {
    let host = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    let older = tempfile::tempdir().unwrap();
    let existing = host.path().join("existing");
    fs::write(&existing, "host").unwrap();
    fs::create_dir(host.path().join("cache")).unwrap();
    let t0 = generation_start().unwrap();
    fs::remove_file(&existing).unwrap();
    for layer in [&older, &authority] {
        fs::create_dir(layer.path().join("cache")).unwrap();
        fs::write(layer.path().join("cache/new"), "sandbox").unwrap();
        fs::write(layer.path().join("existing"), "sandbox").unwrap();
    }
    let layers = [&older, &authority].map(|layer| {
        scan_layer(layer.path(), &|path, attr| {
            Ok((attr == "origin"
                && path.is_file()
                && (layer.path() == authority.path() || path.ends_with("existing")))
            .then(|| {
                if layer.path() == older.path() {
                    b"host".to_vec()
                } else {
                    b"sandbox".to_vec()
                }
            }))
        })
        .unwrap()
    });
    let mut plan = test_plan(host.path(), authority.path(), t0);
    plan.select_layers(&layers).unwrap();
    plan.check().unwrap();
    assert_eq!(
        plan.conflicts.get(Path::new("existing")),
        Some(&("host deleted or moved the original path".into(), true,))
    );
    assert!(!plan.conflicts.contains_key(Path::new("cache/new")));
    assert_eq!(
        plan.entries[Path::new("existing")].origin.as_deref(),
        Some(b"host".as_slice())
    );
}

// Supply kernel metadata without needing CAP_SYS_ADMIN or a writable OverlayFS mount.
fn layer_with_attrs(root: &Path, attrs: &[(&str, &str, &[u8])]) -> Layer {
    scan_layer(root, &|path, attr| {
        let path = path.strip_prefix(root).unwrap();
        Ok(attrs
            .iter()
            .find_map(|&(p, a, value)| (path == Path::new(p) && attr == a).then(|| value.to_vec())))
    })
    .unwrap()
}

#[test]
fn whiteout_breaks_the_origin_chain_before_recreation() {
    let host = tempfile::tempdir().unwrap();
    let existing = host.path().join("file");
    fs::write(&existing, "host").unwrap();
    let t0 = generation_start().unwrap();
    let layers = [b"modified".as_slice(), b"", b"recreated", b"copied up"].map(|contents| {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file"), contents).unwrap();
        let attr = match contents {
            b"modified" => &[("file", "origin", b"host".as_slice())][..],
            b"" => &[("file", "whiteout", b"".as_slice())],
            b"copied up" => &[("file", "origin", b"sandbox".as_slice())],
            _ => &[],
        };
        layer_with_attrs(root.path(), attr)
    });
    let authority = tempfile::tempdir().unwrap();
    fs::write(authority.path().join("file"), "copied up").unwrap();
    let mut plan = test_plan(host.path(), authority.path(), t0);
    plan.select_layers(&layers).unwrap();
    assert!(plan.entries[Path::new("file")].origin.is_none());
    plan.check().unwrap();
    assert!(plan.conflicts.is_empty());
}

#[test]
fn sandbox_redirect_selects_the_subtree_without_a_host_source() {
    let host = tempfile::tempdir().unwrap();
    let older = tempfile::tempdir().unwrap();
    let upper = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    fs::create_dir(older.path().join("cache")).unwrap();
    fs::write(older.path().join("cache/inherited"), "old layer").unwrap();
    fs::write(upper.path().join("cache"), "").unwrap();
    fs::create_dir(upper.path().join("moved")).unwrap();
    fs::write(upper.path().join("moved/changed"), "upper layer").unwrap();
    fs::create_dir(authority.path().join("moved")).unwrap();
    for (path, contents) in [("inherited", "old layer"), ("changed", "upper layer")] {
        fs::write(authority.path().join("moved").join(path), contents).unwrap();
    }
    let layers = [
        layer_with_attrs(older.path(), &[("cache", "opaque", b"y")]),
        layer_with_attrs(
            upper.path(),
            &[
                ("cache", "whiteout", b""),
                ("moved", "redirect", b"/cache"),
                ("moved", "origin", b"sandbox"),
            ],
        ),
    ];
    let mut plan = test_plan(host.path(), authority.path(), generation_start().unwrap());
    plan.backing_layers = vec![
        open_root(older.path()).unwrap(),
        open_root(upper.path()).unwrap(),
    ];
    plan.select_layers(&layers).unwrap();
    assert!(plan.redirects.is_empty());
    assert!(plan.entries.contains_key(Path::new("moved/inherited")));
    plan.check().unwrap();
    assert!(plan.conflicts.is_empty());
    plan.apply().unwrap();
    assert_eq!(
        fs::read(host.path().join("moved/inherited")).unwrap(),
        b"old layer"
    );
}

#[test]
fn host_redirect_survives_copy_up_and_another_rename() {
    let host = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let third = tempfile::tempdir().unwrap();
    let authority = tempfile::tempdir().unwrap();
    fs::create_dir(host.path().join("old")).unwrap();
    fs::write(host.path().join("old/file"), "host").unwrap();
    fs::write(first.path().join("old"), "").unwrap();
    fs::create_dir(first.path().join("new")).unwrap();
    fs::create_dir(second.path().join("new")).unwrap();
    fs::write(second.path().join("new/file"), "copy up").unwrap();
    fs::write(third.path().join("new"), "").unwrap();
    fs::create_dir(third.path().join("final")).unwrap();
    let layers = [
        layer_with_attrs(
            first.path(),
            &[
                ("old", "whiteout", b""),
                ("new", "redirect", b"old"),
                ("new", "origin", b"host"),
            ],
        ),
        layer_with_attrs(second.path(), &[("new/file", "origin", b"host file")]),
        layer_with_attrs(
            third.path(),
            &[
                ("new", "whiteout", b""),
                ("final", "redirect", b"/new"),
                ("final", "origin", b"sandbox dir"),
            ],
        ),
    ];
    let t0 = generation_start().unwrap();
    for destination in ["new", "final"] {
        let view = authority.path().join(destination);
        fs::create_dir(&view).unwrap();
        fs::write(view.join("file"), "copy up").unwrap();
        let mut plan = test_plan(host.path(), authority.path(), t0);
        let depth = if destination == "new" { 2 } else { 3 };
        plan.select_layers(&layers[..depth]).unwrap();
        assert_eq!(plan.redirects.len(), 1);
        assert_eq!(plan.redirects[0].source, Path::new("old"));
        assert_eq!(plan.redirects[0].destination, Path::new(destination));
        assert!(
            plan.entries[&Path::new(destination).join("file")]
                .origin
                .is_none()
        );
        plan.check().unwrap();
        assert!(plan.conflicts.is_empty());
        fs::remove_dir_all(view).unwrap();
    }
    fs::create_dir(authority.path().join("final")).unwrap();
    fs::remove_dir_all(host.path().join("old")).unwrap();
    let mut plan = test_plan(host.path(), authority.path(), t0);
    plan.select_layers(&layers).unwrap();
    plan.check().unwrap();
    assert_eq!(
        plan.conflicts[Path::new("old")],
        (
            "redirect source disappeared or is no longer a directory".into(),
            false,
        )
    );
    assert!(!plan.conflicts.contains_key(Path::new("new")));
}
