use super::*;
use clap::Parser;

fn install_args(extra: &[&str]) -> BuildArgs {
    let mut argv = vec!["cargo-project-tools", "install"];
    argv.extend(extra);
    match crate::cli::Cli::parse_from(argv).command {
        crate::cli::Command::Install(a) => a.build,
        _ => unreachable!(),
    }
}

fn tool() -> Tool {
    toml::from_str("version = \"1.0.0\"\nfeatures = [\"a\"]\ndefault-features = false\n").unwrap()
}

#[test]
fn build_settings_become_config() {
    let build: Build = toml::from_str(
        "profile = \"release\"\nrustflags = [\"-Ctarget-cpu=x86-64-v2\"]\n[profile-settings]\nopt-level = \"z\"\ncodegen-units = 1\n",
    )
    .unwrap();
    let args = cargo_args(&tool(), &build, &install_args(&["-j", "4"]));
    let s = args.join(" ");
    assert!(s.contains("--features a --no-default-features"));
    assert!(s.contains("--profile release"));
    assert!(s.contains("--config profile.release.opt-level=\"z\""));
    assert!(s.contains("--config profile.release.codegen-units=1"));
    assert!(s.contains("--config build.rustflags=[\"-Ctarget-cpu=x86-64-v2\"]"));
    assert!(s.contains("--jobs 4"));
}

#[test]
fn feature_selection_args() {
    assert_eq!(
        feature_args(&tool()),
        ["--features", "a", "--no-default-features"]
    );
    let plain: Tool = toml::from_str("version = \"1.0.0\"\n").unwrap();
    assert!(feature_args(&plain).is_empty());
}

#[test]
fn stamp_ignores_noise_flags() {
    let build = Build::default();
    let a = cargo_args(&tool(), &build, &install_args(&[]));
    let b = cargo_args(
        &tool(),
        &build,
        &install_args(&["-j", "8", "-v", "--offline"]),
    );
    let c = cargo_args(&tool(), &build, &install_args(&["--debug"]));
    assert_eq!(
        stamp_key("t", &tool(), "lock", "", &a, None),
        stamp_key("t", &tool(), "lock", "", &b, None)
    );
    assert_ne!(
        stamp_key("t", &tool(), "lock", "", &a, None),
        stamp_key("t", &tool(), "lock", "", &c, None)
    );
    assert_ne!(
        stamp_key("t", &tool(), "lock", "", &a, None),
        stamp_key("t", &tool(), "lock2", "", &a, None)
    );
    assert_ne!(
        stamp_key("t", &tool(), "lock", "", &a, None),
        stamp_key("t", &tool(), "lock", "review", &a, None)
    );
}

#[test]
fn stamp_depends_on_platform() {
    let args = cargo_args(&tool(), &Build::default(), &install_args(&[]));
    let key = |os, arch| stamp_key_on("t", &tool(), "lock", "", &args, None, os, arch);
    assert_ne!(key("macos", "x86_64"), key("macos", "aarch64"));
    assert_ne!(key("linux", "x86_64"), key("macos", "x86_64"));
}

#[test]
fn the_review_resolves_with_the_builds_flags_and_config() {
    let build: Build = toml::from_str(
        "profile = \"release\"\nrustflags = [\"--cfg\", \"tokio_unstable\"]\n[profile-settings]\nopt-level = \"z\"\n",
    )
    .unwrap();
    let resolve = resolve_config(&build, &["net.offline=true".to_string()]);
    assert_eq!(
        resolve,
        [
            "--config",
            "build.rustflags=[\"--cfg\", \"tokio_unstable\"]",
            "--config",
            "net.offline=true",
        ]
    );
    // And the build passes the same.
    let args = cargo_args(
        &tool(),
        &build,
        &install_args(&["--config", "net.offline=true"]),
    )
    .join(" ");
    assert!(args.contains(&resolve.join(" ")), "{args}");
}

#[test]
fn stamp_depends_on_targets() {
    let args = cargo_args(&tool(), &Build::default(), &install_args(&[]));
    let linux = ["x86_64-unknown-linux-gnu".to_string()];
    let both = [linux[0].clone(), "aarch64-apple-darwin".to_string()];
    let key = |t: Option<&[String]>| stamp_key("t", &tool(), "lock", "", &args, t);
    assert_ne!(key(Some(&linux)), key(Some(&both)));
    assert_ne!(key(Some(&linux)), key(None));
}

#[test]
fn the_build_is_offline_and_puts_its_private_bin_last_on_path() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let target = project.target_dir("t");
    let root = project.install_root("t");
    fs::create_dir_all(&target).unwrap();
    let cmd = build_command(&target, &root, tmp.path(), &[], &[], None).unwrap();
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args.iter().filter(|a| *a == "--offline").count(), 1);
    let path = cmd
        .get_envs()
        .find(|(k, _)| *k == "PATH")
        .and_then(|(_, v)| v)
        .unwrap();
    assert_eq!(std::env::split_paths(path).last(), Some(root.join("bin")));
    // The root is inside the build directory, the only place the sandbox may write.
    assert!(root.starts_with(&target));
    let at = args.iter().position(|a| a == "--root").unwrap();
    assert_eq!(args[at + 1], root.to_string_lossy());

    // Not twice when the user passed it.
    let cmd = build_command(&target, &root, tmp.path(), &[], &["--offline".into()], None).unwrap();
    assert_eq!(cmd.get_args().filter(|a| *a == "--offline").count(), 1);
}

#[test]
fn a_wrapper_runs_the_same_install_through_cargo_auditable() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let target = project.target_dir("t");
    let root = project.install_root("t");
    fs::create_dir_all(&target).unwrap();
    let wrapper = target.join("stage1/bin/cargo-auditable");
    let plain = build_command(&target, &root, tmp.path(), &[], &[], None).unwrap();
    let wrapped = build_command(&target, &root, tmp.path(), &[], &[], Some(&wrapper)).unwrap();
    assert_eq!(wrapped.get_program(), wrapper.as_os_str());
    let args: Vec<_> = wrapped.get_args().collect();
    assert_eq!(args[0], "auditable");
    // The rest is the plain command's, word for word.
    assert!(
        args[1..]
            .iter()
            .eq(plain.get_args().collect::<Vec<_>>().iter())
    );
    let env = |cmd: &Command, key: &str| {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.map(ToOwned::to_owned))
    };
    // cargo-auditable runs `$CARGO`, which is what we'd have run.
    assert_eq!(env(&wrapped, "CARGO").as_deref(), Some(plain.get_program()));
    for key in [
        "GIT_ALLOW_PROTOCOL",
        "CARGO_NET_GIT_FETCH_WITH_CLI",
        "GIT_CEILING_DIRECTORIES",
        "PATH",
    ] {
        assert_eq!(env(&wrapped, key), env(&plain, key), "{key}");
    }
}

#[test]
fn cargo_auditable_is_built_for_this_machine() {
    let args: Vec<String> = [
        "--profile",
        "release",
        "--target",
        "x86_64-pc-windows-msvc",
        "--locked",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(host_only(args), ["--profile", "release", "--locked"]);
}

#[test]
fn binary_names_get_the_target_suffix() {
    assert_eq!(exe_suffix(None), std::env::consts::EXE_SUFFIX);
    assert_eq!(exe_suffix(Some("x86_64-pc-windows-msvc")), ".exe");
    assert_eq!(exe_suffix(Some("wasm32-wasip1")), ".wasm");
    assert_eq!(exe_suffix(Some("aarch64-apple-darwin")), "");
}

#[test]
fn only_the_named_regular_files_are_copied() {
    let tmp = tempfile::tempdir().unwrap();
    let from = tmp.path().join("root/bin");
    let to = tmp.path().join("bin");
    fs::create_dir_all(&from).unwrap();
    fs::write(from.join("tool"), b"binary").unwrap();
    // Something a build script left behind under another tool's name.
    fs::write(from.join("other-tool"), b"planted").unwrap();

    let names = vec!["tool".to_string(), "tool-extra".to_string()];
    let copied = copy_bins(&from, &to, &names, false).unwrap();
    assert_eq!(copied, ["tool"]);
    assert_eq!(fs::read(to.join("tool")).unwrap(), b"binary");
    assert!(!to.join("other-tool").exists());
    assert!(!to.join("tool-extra").exists());

    // With `bins` set, each one must be there.
    let err = copy_bins(&from, &to, &names, true).unwrap_err();
    assert!(err.to_string().contains("tool-extra"), "{err}");

    // None of them at all is an error too.
    assert!(copy_bins(&from, &to, &["nothing".to_string()], false).is_err());
}

#[cfg(unix)]
#[test]
fn copying_refuses_links() {
    let tmp = tempfile::tempdir().unwrap();
    let from = tmp.path().join("root/bin");
    let to = tmp.path().join("bin");
    fs::create_dir_all(&from).unwrap();
    fs::write(tmp.path().join("elsewhere"), b"x").unwrap();
    std::os::unix::fs::symlink(tmp.path().join("elsewhere"), from.join("tool")).unwrap();
    let names = vec!["tool".to_string()];
    let err = copy_bins(&from, &to, &names, true).unwrap_err();
    assert!(err.to_string().contains("regular file"), "{err}");

    // Nor a linked `bin` directory.
    let linked = tmp.path().join("linked");
    std::os::unix::fs::symlink(&to, &linked).unwrap();
    fs::create_dir_all(&to).unwrap();
    let err = copy_bins(&linked, &tmp.path().join("out"), &names, true).unwrap_err();
    assert!(err.to_string().contains("isn't a directory"), "{err}");
}

#[cfg(unix)]
#[test]
fn copied_binaries_keep_their_mode() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let from = tmp.path().join("root/bin");
    let to = tmp.path().join("bin");
    fs::create_dir_all(&from).unwrap();
    fs::write(from.join("tool"), b"binary").unwrap();
    fs::set_permissions(from.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
    copy_bins(&from, &to, &["tool".to_string()], true).unwrap();
    let mode = fs::metadata(to.join("tool")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
}

#[test]
fn the_sandbox_choice_names_the_setting_that_applied() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let os = std::env::consts::OS;
    let text = format!(
        "[build]\nsandbox = \"auto\"\n\n[build.sandbox-os]\n{os} = \"require\"\n\n[tool.t]\nversion = \"1.0.0\"\n"
    );
    fs::write(project.config_path(), &text).unwrap();
    let config: crate::config::Config = toml::from_str(&text).unwrap();
    let tool = &config.tool["t"];
    let build = config.build.merged(tool.build.as_ref());

    let c = sandbox_choice(&project, "t", tool, &build, &install_args(&[]));
    assert_eq!(c.mode, SandboxMode::Require);
    assert_eq!(c.line, Some(5));
    assert!(!c.from_cli);

    let c = sandbox_choice(
        &project,
        "t",
        tool,
        &build,
        &install_args(&["--sandbox", "off"]),
    );
    assert_eq!((c.mode, c.from_cli, c.line), (SandboxMode::Off, true, None));
    let c = sandbox_choice(
        &project,
        "t",
        tool,
        &build,
        &install_args(&["--no-sandbox"]),
    );
    assert_eq!(c.mode, SandboxMode::Off);
    assert!(
        crate::cli::Cli::try_parse_from([
            "cargo-project-tools",
            "install",
            "--sandbox",
            "auto",
            "--no-sandbox"
        ])
        .is_err()
    );
}

/// A checkout with a lock and vendored dependencies under `target/`, as `check` leaves it.
fn prepared_checkout(target: &Path) -> (source::Checkout, vendor::Vendored) {
    let root = target.join("src");
    let package = root.join("t");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
    fs::write(root.join("Cargo.lock"), "lock").unwrap();
    fs::create_dir_all(target.join("vendor")).unwrap();
    let config = target.join("vendor-config.toml");
    fs::write(&config, "[source]").unwrap();
    let checkout = source::Checkout::kept(
        root.clone(),
        root,
        package,
        "1.0.0".into(),
        None,
        Some("cc".into()),
    );
    let vendored = vendor::Vendored {
        dir: target.join("vendor"),
        config_args: vec!["--config".into(), config.to_string_lossy().into_owned()],
    };
    (checkout, vendored)
}

#[test]
fn what_check_prepared_is_reused_only_as_it_was_left() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path();
    let (checkout, vendored) = prepared_checkout(target);
    write_prepared(target, "k", &checkout, &vendored).unwrap();

    let (c, v) = read_prepared(target, "k", "lock").unwrap();
    assert_eq!(c.package_dir, checkout.package_dir);
    assert_eq!(c.checksum.as_deref(), Some("cc"));
    assert_eq!(v.config_args, vendored.config_args);

    // Another lock, settings or review (the key), or a changed vendor config: fetch again.
    assert!(read_prepared(target, "other", "lock").is_none());
    assert!(read_prepared(target, "k", "other lock").is_none());
    fs::write(target.join("vendor-config.toml"), "[source.x]").unwrap();
    assert!(read_prepared(target, "k", "lock").is_none());

    // Paths that leave the checkout aren't followed.
    let mut p: Prepared =
        serde_json::from_str(&fs::read_to_string(target.join(PREPARED)).unwrap()).unwrap();
    p.package_dir = PathBuf::from("../t");
    fs::write(target.join(PREPARED), serde_json::to_string(&p).unwrap()).unwrap();
    assert!(read_prepared(target, "k", "lock").is_none());

    forget_prepared(target).unwrap();
    assert!(!target.join(PREPARED).exists());
    forget_prepared(target).unwrap();
}

#[test]
fn an_offline_install_needs_what_check_prepared() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let lock = project.lock_path("t");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(
        &lock,
        "version = 4\n\n[[package]]\nname = \"t\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    let tool = tool();
    let known = review::KnownMap::new();
    let args = install_args(&["--offline", "--sandbox", "off"]);
    let run = |force: bool| {
        install(
            &project,
            "t",
            &tool,
            &Build::default(),
            &args,
            Options {
                force,
                auto_approve: false,
                picks: &[],
                from: &known,
                stage: Stage::Install,
                checksums: Checksums::Write,
                targets: None,
                auditable: None,
            },
        )
        .map_err(|e| format!("{e:#}"))
        .unwrap_err()
    };
    // The error names the tool, for its `error` record.
    let tool_of = |force: bool| {
        install(
            &project,
            "t",
            &tool,
            &Build::default(),
            &args,
            Options {
                force,
                auto_approve: false,
                picks: &[],
                from: &known,
                stage: Stage::Install,
                checksums: Checksums::Write,
                targets: None,
                auditable: None,
            },
        )
        .unwrap_err()
        .downcast_ref::<output::ForTool>()
        .map(|t| t.tool.clone())
    };
    assert_eq!(tool_of(false).as_deref(), Some("t"));
    let err = run(false);
    assert!(
        err.contains("isn't prepared for an offline install"),
        "{err}"
    );
    assert!(!err.contains("--force"), "{err}");

    // Up to date, so `check` didn't prepare it: forcing a rebuild needs `check --force`.
    fs::create_dir_all(project.bin_dir()).unwrap();
    fs::write(project.bin_dir().join("t"), "binary").unwrap();
    checksum::write(&project, "t", &["t".into()]).unwrap();
    let key = stamp_key(
        "t",
        &tool,
        &fs::read_to_string(&lock).unwrap(),
        &review::file_digest(&project, "t").unwrap(),
        &cargo_args(&tool, &Build::default(), &args),
        None,
    );
    let stamp = project.stamp_path("t");
    fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    fs::write(
        &stamp,
        serde_json::to_string(&Stamp {
            key,
            bins: vec!["t".into()],
        })
        .unwrap(),
    )
    .unwrap();
    let err = run(true);
    assert!(err.contains("check --force"), "{err}");
}

#[test]
fn tools_built_with_cargo_auditable_have_their_own_key() {
    let key = || stamp_key("t", &tool(), "lock", "", &[], None);
    // Without it, stamps from before stay valid.
    assert_eq!(wrapped_key(key(), None), key());
    let with = wrapped_key(key(), Some("0.7.7\0lockhash"));
    assert_ne!(with, key());
    // Another version or lock of cargo-auditable rebuilds the tool.
    assert_ne!(with, wrapped_key(key(), Some("0.7.8\0lockhash")));
    assert_ne!(with, wrapped_key(key(), Some("0.7.7\0other")));

    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let lock = project.lock_path(AUDITABLE);
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(&lock, "version = 4\n").unwrap();
    let auditable = tool();
    let id = auditable_id(&project, &auditable).unwrap();
    fs::write(&lock, "version = 4\n# changed\n").unwrap();
    assert_ne!(auditable_id(&project, &auditable).unwrap(), id);
}

#[test]
fn the_wrapper_is_the_installed_cargo_auditable_and_matches_its_checksum() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let dir = project.target_dir("t").join("auditable");
    let name = format!("{AUDITABLE}{}", std::env::consts::EXE_SUFFIX);
    let err = format!("{:#}", wrapper_in(&project, &dir).unwrap_err());
    assert!(err.contains("isn't installed"), "{err}");

    let bin = project.bin_dir();
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join(&name), b"auditable").unwrap();
    checksum::write(&project, AUDITABLE, std::slice::from_ref(&name)).unwrap();
    let wrapper = wrapper_in(&project, &dir).unwrap();
    assert_eq!(wrapper, dir.join(&name));
    assert_eq!(fs::read(&wrapper).unwrap(), b"auditable");

    // A binary that changed since it was installed isn't run.
    fs::write(bin.join(&name), b"replaced").unwrap();
    let err = format!("{:#}", wrapper_in(&project, &dir).unwrap_err());
    assert!(err.contains("doesn't match its checksum"), "{err}");
}

#[cfg(unix)]
#[test]
fn the_wrapper_is_never_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let bin = project.bin_dir();
    fs::create_dir_all(&bin).unwrap();
    fs::write(tmp.path().join("elsewhere"), b"auditable").unwrap();
    std::os::unix::fs::symlink(tmp.path().join("elsewhere"), bin.join(AUDITABLE)).unwrap();
    fs::write(
        checksum::path(&project, AUDITABLE),
        format!(
            "{}  {AUDITABLE}\n",
            checksum::file_sha256(&tmp.path().join("elsewhere")).unwrap()
        ),
    )
    .unwrap();
    let err = format!(
        "{:#}",
        wrapper_in(&project, &project.target_dir("t").join("auditable")).unwrap_err()
    );
    assert!(err.contains("isn't a regular file"), "{err}");
}

#[test]
fn stamp_depends_on_dependency_overrides() {
    let args = cargo_args(&tool(), &Build::default(), &install_args(&[]));
    let key = |t: &Tool| stamp_key("t", t, "lock", "", &args, None);
    let with = |req: &str| {
        let mut t = tool();
        t.dependency_overrides.insert("dep".into(), req.into());
        t
    };
    assert_ne!(key(&tool()), key(&with("=1.0.1")));
    assert_ne!(key(&with("=1.0.1")), key(&with("=1.0.2")));
}

#[test]
fn a_stamp_binary_name_must_stay_in_bin() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let stamp = project.stamp_path("t");
    fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    let write = |bins: &[&str]| {
        fs::write(
            &stamp,
            serde_json::to_string(&Stamp {
                key: "k".into(),
                bins: bins.iter().map(ToString::to_string).collect(),
            })
            .unwrap(),
        )
        .unwrap();
    };
    write(&["t"]);
    assert_eq!(installed_bins(&project, "t").unwrap(), ["t"]);
    // A stamp from a cache could name anything; `remove` deletes what it names.
    write(&["../escape"]);
    assert!(installed_bins(&project, "t").is_err());
    write(&["/absolute"]);
    assert!(installed_bins(&project, "t").is_err());
}
