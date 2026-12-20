use super::*;

fn writable(dir: &Path) -> Writable {
    Writable {
        dirs: vec![dir.join("out")],
        files: vec![dir.join("root/.crates.toml")],
    }
}

#[test]
fn the_profile_denies_the_network_and_writes_elsewhere() {
    let w = Writable {
        dirs: vec![PathBuf::from("/p/targets/tool")],
        files: vec![PathBuf::from("/p/.crates.toml"), PathBuf::from("/p/a\"b")],
    };
    let profile = seatbelt_profile(&w, &Readable::default());
    assert!(profile.contains("(deny network*)"), "{profile}");
    assert!(profile.contains("(deny appleevent-send)"), "{profile}");
    assert!(profile.contains("(deny file-write*)"), "{profile}");
    // Raw disks and memory devices are denied after /dev is allowed.
    let dev = profile.find("(subpath \"/dev\")").unwrap();
    let disk = profile.find("r?disk").unwrap();
    assert!(dev < disk, "{profile}");
    assert!(
        profile.contains("(subpath \"/p/targets/tool\")"),
        "{profile}"
    );
    assert!(
        profile.contains("(literal \"/p/.crates.toml\")"),
        "{profile}"
    );
    assert!(profile.contains("(literal \"/p/a\\\"b\")"), "{profile}");
}

#[test]
fn bwrap_binds_only_what_is_writable() {
    let w = Writable {
        dirs: vec![PathBuf::from("/p/targets/tool")],
        files: vec![PathBuf::from("/p/.crates.toml")],
    };
    let args: Vec<String> = bwrap_args(&w, &Readable::default())
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let line = args.join(" ");
    assert!(line.starts_with("--ro-bind / / "), "{line}");
    assert!(line.contains("--unshare-net"), "{line}");
    // A fresh /proc of its own pid namespace, and no terminal signals.
    assert!(line.contains("--unshare-pid"), "{line}");
    assert!(line.contains("--proc /proc"), "{line}");
    assert!(line.contains("--new-session"), "{line}");
    assert!(
        line.contains("--bind /p/targets/tool /p/targets/tool"),
        "{line}"
    );
    assert!(
        line.contains("--bind /p/.crates.toml /p/.crates.toml"),
        "{line}"
    );
}

fn choice(mode: SandboxMode, from_cli: bool) -> Choice {
    Choice {
        mode,
        from_cli,
        line: Some(7),
    }
}

#[test]
fn the_mode_decides_what_a_missing_sandbox_means() {
    let missing: std::result::Result<Kind, String> = Err("bwrap isn't on PATH".into());
    let found = Ok(Kind::SandboxExec);

    assert_eq!(
        decide("t", &choice(SandboxMode::Off, false), &found).unwrap(),
        None
    );
    assert_eq!(
        decide("t", &choice(SandboxMode::Auto, false), &found).unwrap(),
        Some(Kind::SandboxExec)
    );
    // Auto carries on without one; require fails, naming where it was required.
    assert_eq!(
        decide("t", &choice(SandboxMode::Auto, false), &missing).unwrap(),
        None
    );
    let err = decide("t", &choice(SandboxMode::Require, false), &missing)
        .unwrap_err()
        .to_string();
    assert!(err.contains("sandbox = \"require\""), "{err}");
    assert!(err.contains("bwrap isn't on PATH"), "{err}");
    let err = decide("t", &choice(SandboxMode::Require, true), &missing)
        .unwrap_err()
        .to_string();
    assert!(err.contains("--sandbox require"), "{err}");
}

#[test]
fn kinds_have_record_names() {
    assert_eq!(Kind::SandboxExec.name(), "sandbox-exec");
    assert_eq!(Kind::Bwrap(PathBuf::from("/usr/bin/bwrap")).name(), "bwrap");
}

/// A sandboxed `/bin/sh -c script` in `dir`, or `None` where this machine has no sandbox.
fn sandboxed(dir: &Path, script: &str) -> Option<std::process::Output> {
    let kind = available().ok()?;
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", script]).current_dir(dir);
    let mut cmd = wrap(cmd, &kind, &writable(dir), &dir.join("out/tmp")).unwrap();
    Some(cmd.output().unwrap())
}

#[test]
fn a_sandboxed_command_writes_only_where_allowed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(dir.join("root")).unwrap();
    let Some(out) = sandboxed(
        &dir,
        "echo in > out/file; echo in > root/.crates.toml; echo out > outside; echo tmp > \"$TMPDIR/t\"",
    ) else {
        return;
    };
    // The shell carries on after the refused write.
    assert!(String::from_utf8_lossy(&out.stderr).contains("outside"));
    assert_eq!(fs::read_to_string(dir.join("out/file")).unwrap(), "in\n");
    assert_eq!(
        fs::read_to_string(dir.join("root/.crates.toml")).unwrap(),
        "in\n"
    );
    assert_eq!(fs::read_to_string(dir.join("out/tmp/t")).unwrap(), "tmp\n");
    assert!(!dir.join("outside").exists());
}

#[test]
fn a_sandboxed_command_has_no_network() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    // Only the loopback: nothing leaves the machine even when the sandbox lets it through.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    // Unsandboxed, bash reaches it, so a failure below is the sandbox's doing.
    let reachable = Command::new("bash")
        .args(["-c", &probe])
        .status()
        .is_ok_and(|s| s.success());
    if !reachable {
        return;
    }
    fs::create_dir_all(dir.join("root")).unwrap();
    let Some(out) = sandboxed(&dir, &format!("bash -c '{probe}'")) else {
        return;
    };
    assert!(!out.status.success());
}

/// A fake home with a secret, a toolchain, a `CARGO_HOME` with credentials, a project with
/// a toolchain file and its build directory.
fn fake_home(home: &Path) -> Readable {
    for d in [
        "cargo",
        "rustup/toolchains",
        "bin",
        "project/.project-tools/targets/t",
        ".ssh",
    ] {
        fs::create_dir_all(home.join(d)).unwrap();
    }
    fs::write(home.join(".ssh/id"), "secret").unwrap();
    fs::write(home.join("cargo/config.toml"), "config").unwrap();
    fs::write(home.join("cargo/credentials.toml"), "token").unwrap();
    fs::write(home.join("rustup/toolchains/rustc"), "rustc").unwrap();
    fs::write(home.join("project/rust-toolchain.toml"), "toolchain").unwrap();
    fs::write(home.join("project/.env"), "project secret").unwrap();
    let writable = Writable {
        dirs: vec![home.join("project/.project-tools/targets/t")],
        files: Vec::new(),
    };
    readable(&Places {
        home,
        cargo_home: &home.join("cargo"),
        rustup_home: &home.join("rustup"),
        sysroot: None,
        path: &[
            home.join("bin"),
            home.to_path_buf(),
            PathBuf::from("/usr/bin"),
        ],
        cwd: &home.join("project"),
        writable: &writable,
    })
}

#[test]
fn only_what_the_build_needs_stays_readable_in_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let r = fake_home(&home);
    assert_eq!(r.home.as_deref(), Some(home.as_path()));
    for d in ["cargo", "rustup", "bin", "project/.project-tools/targets/t"] {
        assert!(r.dirs.contains(&home.join(d)), "{d}: {r:?}");
    }
    // Not the home directory itself through `PATH`, nor `/usr/bin`, which isn't hidden.
    assert!(!r.dirs.contains(&home));
    assert!(!r.dirs.iter().any(|d| d.starts_with("/usr")));
    assert!(r.files.contains(&home.join("project/rust-toolchain.toml")));
    assert!(r.files.contains(&home.join(".cargo/config.toml")));
    assert!(!r.files.iter().any(|f| !f.starts_with(&home)));
    assert!(r.hidden.contains(&home.join("cargo/credentials.toml")));

    let profile = seatbelt_profile(
        &Writable {
            dirs: Vec::new(),
            files: Vec::new(),
        },
        &r,
    );
    let deny_home = profile.find("(deny file-read-data (subpath").unwrap();
    let allow = profile.find("(allow file-read-data").unwrap();
    let deny_creds = profile.rfind("(deny file-read-data").unwrap();
    // Later rules win: hide home, show what's needed, hide the credentials again.
    assert!(deny_home < allow && allow < deny_creds, "{profile}");
}

#[test]
fn a_root_home_hides_nothing() {
    let w = Writable {
        dirs: Vec::new(),
        files: Vec::new(),
    };
    let r = readable(&Places {
        home: Path::new("/"),
        cargo_home: Path::new("/cargo"),
        rustup_home: Path::new("/rustup"),
        sysroot: None,
        path: &[],
        cwd: Path::new("/"),
        writable: &w,
    });
    assert_eq!(r, Readable::default());
}

#[test]
fn the_environment_keeps_what_compilers_read() {
    for kept in [
        "PATH",
        "HOME",
        "CARGO_HOME",
        "RUSTFLAGS",
        "CC_x86_64_unknown_linux_gnu",
        "LC_ALL",
        "SDKROOT",
    ] {
        assert!(keeps_env(kept), "{kept}");
    }
    for dropped in [
        "GITHUB_TOKEN",
        "CARGO_REGISTRY_TOKEN",
        "CARGO_REGISTRIES_MINE_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
        "SSH_AUTH_SOCK",
        "CARGO_HTTP_PASSWORD",
        // A proxy URL can carry a password, and no prefix rule keeps it by accident.
        "CARGO_HTTP_PROXY",
        "HTTPS_PROXY",
    ] {
        assert!(!keeps_env(dropped), "{dropped}");
    }
}

#[test]
fn a_sandboxed_command_reads_only_what_is_readable_in_home() {
    let Ok(kind) = available() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let r = fake_home(&home);
    let w = Writable {
        dirs: Vec::new(),
        files: Vec::new(),
    };
    // Absolute paths: bwrap starts the command in the cwd it was given, the project.
    let h = home.display();
    let script = format!(
        "cat {h}/.ssh/id; cat {h}/project/.env; cat {h}/cargo/credentials.toml; \
         cat {h}/cargo/config.toml {h}/rustup/toolchains/rustc {h}/project/rust-toolchain.toml"
    );
    let mut cmd = match &kind {
        Kind::SandboxExec => {
            let mut c = Command::new(SANDBOX_EXEC);
            c.arg("-p").arg(seatbelt_profile(&w, &r));
            c
        }
        Kind::Bwrap(bwrap) => {
            let mut c = Command::new(bwrap);
            c.args(bwrap_args(&w, &r)).arg("--");
            c
        }
    };
    let out = cmd
        .args(["/bin/sh", "-c", &script])
        .current_dir(home.join("project"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout,
        "configrustctoolchain",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_sandboxed_command_gets_no_tokens() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(dir.join("root")).unwrap();
    let Ok(kind) = available() else {
        return;
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo \"[$GITHUB_TOKEN][$PATH_SET]\""])
        .current_dir(&dir)
        .env("PATH_SET", "ours")
        .env("GITHUB_TOKEN", "set-by-us-is-kept");
    let out = wrap(cmd, &kind, &writable(&dir), &dir.join("out/tmp"))
        .unwrap()
        .output()
        .unwrap();
    // What the command sets itself stays; this process's own tokens don't get through,
    // which `keeps_env` covers, as tests can't safely change their own environment.
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[set-by-us-is-kept][ours]\n"
    );
}
