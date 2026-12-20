use super::*;

#[test]
fn stubs_cover_declared_targets() {
    let paths = stub_paths(
        r#"
        [package]
        name = "x"
        build = "build.rs"
        [lib]
        path = "src/lib.rs"
        [[bin]]
        name = "x"
        path = "src/bin/x.rs"
        "#,
    )
    .unwrap();
    assert!(paths.contains(&PathBuf::from("src/bin/x.rs")));
    assert!(paths.contains(&PathBuf::from("build.rs")));
}

fn member_checkout(root: &Path) -> Checkout {
    Checkout {
        root: root.to_path_buf(),
        workspace_root: root.join("ws"),
        package_dir: root.join("ws/crates/tool"),
        version: "1.0.0".into(),
        commit: None,
        checksum: None,
        _tmp: None,
    }
}

#[test]
fn search_dirs_stop_at_checkout_root() {
    let root = Path::new("/x/src");
    let dirs = search_dirs(&member_checkout(root)).unwrap();
    assert_eq!(
        dirs,
        [
            root.join("ws/crates/tool"),
            root.join("ws/crates"),
            root.join("ws"),
            root.to_path_buf(),
        ]
    );
}

#[test]
fn search_dirs_never_leave_the_checkout() {
    // A package path spelled differently from the root (e.g. through a link) must not walk
    // up into the user's directories.
    let mut checkout = member_checkout(Path::new("/x/src"));
    checkout.package_dir = PathBuf::from("/private/x/src/ws/crates/tool");
    assert!(search_dirs(&checkout).is_err());
    assert!(strip_toolchain(&checkout).is_err());
}

#[test]
fn cargo_config_above_the_checkout_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    let checkout = member_checkout(&project.join(".project-tools/targets/tool/src"));
    fs::create_dir_all(&checkout.package_dir).unwrap();
    // The project's own config is the user's.
    fs::create_dir_all(project.join(".cargo")).unwrap();
    refuse_config_above(project, &checkout).unwrap();
    for dir in [
        ".project-tools/targets/tool",
        ".project-tools/targets",
        ".project-tools",
    ] {
        let cargo = project.join(dir).join(".cargo");
        fs::create_dir(&cargo).unwrap();
        let err = refuse_config_above(project, &checkout)
            .unwrap_err()
            .to_string();
        assert!(err.contains("isn't reviewed"), "{err}");
        fs::remove_dir(&cargo).unwrap();
    }
}

#[test]
fn toolchain_files_are_removed_along_the_search_path() {
    let tmp = tempfile::tempdir().unwrap();
    let checkout = member_checkout(tmp.path());
    fs::create_dir_all(&checkout.package_dir).unwrap();
    fs::write(checkout.package_dir.join("rust-toolchain.toml"), "").unwrap();
    fs::write(checkout.workspace_root.join("rust-toolchain"), "").unwrap();
    fs::write(tmp.path().join("rust-toolchain.toml"), "").unwrap();
    fs::write(checkout.package_dir.join("keep.toml"), "").unwrap();

    strip_toolchain(&checkout).unwrap();

    assert!(!checkout.package_dir.join("rust-toolchain.toml").exists());
    assert!(!checkout.workspace_root.join("rust-toolchain").exists());
    assert!(!tmp.path().join("rust-toolchain.toml").exists());
    assert!(checkout.package_dir.join("keep.toml").exists());
}

#[test]
fn stubs_reject_escaping_paths() {
    assert!(stub_paths("[[bin]]\nname = \"x\"\npath = \"../x.rs\"\n").is_err());
}

/// A checkout of the package at `dir`, its own workspace.
fn package_checkout(dir: &Path) -> Checkout {
    Checkout::at(dir.to_path_buf(), dir.to_path_buf(), dir.to_path_buf())
}

fn overrides(list: &[(&str, &str)]) -> Overrides {
    list.iter()
        .map(|(d, r)| (d.to_string(), r.to_string()))
        .collect()
}

#[test]
fn overrides_replace_every_requirement_on_the_package() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("Cargo.toml"),
        r#"[package]
name = "tool"

[dependencies]
dep = "=1.0.0" # pinned upstream
other = "1"
renamed = { package = "dep", version = "=1.0.0", features = ["x"] }

[build-dependencies]
dep = { version = "1.0" }

[target.'cfg(unix)'.dependencies]
dep = "1"
"#,
    )
    .unwrap();
    apply_overrides(
        &package_checkout(tmp.path()),
        &overrides(&[("dep", "=1.0.1")]),
    )
    .unwrap();
    let text = fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
    assert!(
        text.contains("dep = \"=1.0.1\" # pinned upstream\n"),
        "{text}"
    );
    assert!(text.contains("other = \"1\"\n"), "{text}");
    assert!(
        text.contains("renamed = { package = \"dep\", version = \"=1.0.1\", features = [\"x\"] }"),
        "{text}"
    );
    assert!(text.contains("dep = { version = \"=1.0.1\" }"), "{text}");
    assert!(!text.contains("dep = \"1\""), "{text}");
}

#[test]
fn an_inherited_dependency_is_overridden_in_the_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let checkout = member_checkout(tmp.path());
    fs::create_dir_all(&checkout.package_dir).unwrap();
    fs::write(
        checkout.workspace_root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/tool\"]\n\n[workspace.dependencies]\ndep = \"=1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        checkout.manifest_path(),
        "[package]\nname = \"tool\"\n\n[dependencies]\ndep = { workspace = true }\n",
    )
    .unwrap();
    apply_overrides(&checkout, &overrides(&[("dep", "1.0.1")])).unwrap();
    let ws = fs::read_to_string(checkout.workspace_root.join("Cargo.toml")).unwrap();
    assert!(ws.contains("dep = \"1.0.1\""), "{ws}");
    let pkg = fs::read_to_string(checkout.manifest_path()).unwrap();
    assert!(pkg.contains("dep = { workspace = true }"), "{pkg}");
}

#[test]
fn overrides_that_match_nothing_or_no_version_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"tool\"\n\n[dependencies]\nlocal = { path = \"../local\" }\n",
    )
    .unwrap();
    let checkout = package_checkout(tmp.path());
    let err = apply_overrides(&checkout, &overrides(&[("missing", "1")])).unwrap_err();
    assert!(
        format!("{err:#}").contains("doesn't depend on `missing`"),
        "{err:#}"
    );
    let err = apply_overrides(&checkout, &overrides(&[("local", "1")])).unwrap_err();
    assert!(format!("{err:#}").contains("git or a path"), "{err:#}");
}

#[cfg(unix)]
#[test]
fn an_overridden_manifest_must_not_be_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("real.toml"),
        "[package]\nname = \"tool\"\n[dependencies]\ndep = \"1\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(tmp.path().join("real.toml"), tmp.path().join("Cargo.toml"))
        .unwrap();
    let err = apply_overrides(
        &package_checkout(tmp.path()),
        &overrides(&[("dep", "=1.0.0")]),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("is a link"), "{err:#}");
}

#[cfg(unix)]
#[test]
fn an_isolated_manifest_must_not_be_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("real.toml"), "[package]\nname = \"tool\"\n").unwrap();
    std::os::unix::fs::symlink(tmp.path().join("real.toml"), tmp.path().join("Cargo.toml"))
        .unwrap();
    let err = isolate_workspace(&package_checkout(tmp.path())).unwrap_err();
    assert!(format!("{err:#}").contains("is a link"), "{err:#}");
    // The file it points at is untouched.
    let real = fs::read_to_string(tmp.path().join("real.toml")).unwrap();
    assert!(!real.contains("workspace"), "{real}");
}

#[test]
fn a_lock_moves_past_an_exact_requirement_once_it_is_overridden() {
    use crate::test_registry::{Registry, tool};
    let reg = Registry::new(&[("dep", "1.0.0"), ("dep", "1.0.1")]);
    let tmp = tempfile::tempdir().unwrap();
    let manifest = tool(tmp.path(), "1.0.0", &[("dep", "=1.0.0")]);
    let lock_path = tmp.path().join("Cargo.lock");
    let (text, _) =
        crate::lock::shipped_or_generated(&manifest, &lock_path, &reg.cargo_args()).unwrap();
    assert!(text.contains("version = \"1.0.0\""), "{text}");
    let locked = || {
        let mut cmd = crate::process::cargo();
        cmd.args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--manifest-path",
        ])
        .arg(&manifest)
        .args(reg.cargo_args());
        crate::process::output_quiet(&mut cmd)
    };
    locked().unwrap();

    apply_overrides(
        &package_checkout(tmp.path()),
        &overrides(&[("dep", "=1.0.1")]),
    )
    .unwrap();
    // Our lock no longer fits the manifest, so `--locked` builds refuse it.
    assert!(locked().is_err());
    let mut args = vec!["dep".to_string()];
    args.extend(reg.cargo_args());
    crate::lock::cargo_update(&manifest, &args).unwrap();
    let text = fs::read_to_string(&lock_path).unwrap();
    assert!(
        text.contains("name = \"dep\"\nversion = \"1.0.1\""),
        "{text}"
    );
    locked().unwrap();
}
