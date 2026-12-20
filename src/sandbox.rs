//! Runs a tool's build in an OS sandbox: no network, writes only where the build puts its
//! output, and of the home directory only what the build needs: the toolchain,
//! `CARGO_HOME` (without its credentials) and cargo's and rustup's config files. The
//! environment is cut down to what compilers read, so tokens stay out of build scripts.
//! `sandbox-exec` on macOS, `bwrap` on Linux, none elsewhere.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use crate::config::SandboxMode;
use crate::output::{self, Record};
use crate::process;

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Where the sandboxed build may write.
pub struct Writable {
    pub dirs: Vec<PathBuf>,
    /// Single files, created empty when missing.
    pub files: Vec<PathBuf>,
}

/// What the sandboxed build may read of the home directory; the rest of it is hidden.
#[derive(Debug, Default, PartialEq, Eq)]
struct Readable {
    /// The home directory to hide; none when there's nothing to hide.
    home: Option<PathBuf>,
    /// Directories under it that stay readable.
    dirs: Vec<PathBuf>,
    /// Files under it that stay readable, where they exist.
    files: Vec<PathBuf>,
    /// Files inside `dirs` that are hidden all the same.
    hidden: Vec<PathBuf>,
    /// The working directory, when it's in the home directory. Finding it needs the names
    /// in it and each directory above it, but not their files.
    cwd: Option<PathBuf>,
}

/// Where the build looks for things in the home directory.
struct Places<'a> {
    home: &'a Path,
    cargo_home: &'a Path,
    rustup_home: &'a Path,
    /// `rustc --print sysroot`, for a toolchain outside `rustup_home`.
    sysroot: Option<&'a Path>,
    /// `PATH`, for linkers and compilers installed in the home directory.
    path: &'a [PathBuf],
    /// Cargo's working directory: config and toolchain files are found from here up.
    cwd: &'a Path,
    writable: &'a Writable,
}

/// Config files cargo and rustup look for in each directory from the working directory up.
const FOUND_UPWARDS: &[&str] = &[
    ".cargo/config",
    ".cargo/config.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
];

/// Credentials cargo keeps in `CARGO_HOME`.
const CREDENTIALS: &[&str] = &["credentials", "credentials.toml"];

/// What stays readable of the home directory, from `places` with links resolved.
fn readable(places: &Places) -> Readable {
    let Ok(home) = places.home.canonicalize() else {
        return Readable::default();
    };
    // Hiding `/` would hide the system.
    if home.parent().is_none() {
        return Readable::default();
    }
    let under_home = |p: &Path| p.canonicalize().ok().filter(|p| p.starts_with(&home));
    let mut dirs: Vec<PathBuf> = [places.cargo_home, places.rustup_home]
        .into_iter()
        .chain(places.sysroot)
        .chain(places.writable.dirs.iter().map(PathBuf::as_path))
        .filter_map(under_home)
        .collect();
    // A `PATH` entry of the home directory itself would show all of it.
    dirs.extend(
        places
            .path
            .iter()
            .filter_map(|p| under_home(p))
            .filter(|p| *p != home),
    );
    dirs.sort();
    dirs.dedup();
    let mut files: Vec<PathBuf> = places
        .writable
        .files
        .iter()
        .filter_map(|f| under_home(f))
        .collect();
    let cwd = places.cwd.canonicalize().ok();
    for dir in cwd.iter().flat_map(|c| c.ancestors()) {
        files.extend(FOUND_UPWARDS.iter().map(|f| dir.join(f)));
    }
    files.retain(|f| f.starts_with(&home));
    let cwd = cwd.filter(|c| c.starts_with(&home));
    let hidden = places
        .cargo_home
        .canonicalize()
        .map(|c| CREDENTIALS.iter().map(|f| c.join(f)).collect())
        .unwrap_or_default();
    Readable {
        home: Some(home),
        dirs,
        files,
        hidden,
        cwd,
    }
}

/// What stays readable for a build run in `cwd`, from this process's environment.
fn readable_here(cwd: &Path, writable: &Writable) -> Readable {
    let Some(home) = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
    else {
        return Readable::default();
    };
    let from_env = |key: &str, default: &str| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join(default), PathBuf::from)
    };
    let cargo_home = from_env("CARGO_HOME", ".cargo");
    let rustup_home = from_env("RUSTUP_HOME", ".rustup");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let sysroot = process::output(
        Command::new(rustc)
            .args(["--print", "sysroot"])
            .current_dir(cwd),
    )
    .ok()
    .map(|s| PathBuf::from(s.trim()));
    let path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    readable(&Places {
        home: &home,
        cargo_home: &cargo_home,
        rustup_home: &rustup_home,
        sysroot: sysroot.as_deref(),
        path: &path,
        cwd,
        writable,
    })
}

/// Environment variables the build keeps: what cargo, rustup, rustc, C compilers, linkers
/// and pkg-config read. Anything else, such as CI and registry tokens, is left out. Cargo's
/// variables are listed one by one: a prefix match would also keep ones like
/// `CARGO_HTTP_PROXY`, whose value can hold a password.
fn keeps_env(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TERM",
        "LANG",
        "TZ",
        "NO_COLOR",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        "GIT_CEILING_DIRECTORIES",
        "CC",
        "CXX",
        "AR",
        "LD",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "CPPFLAGS",
        // Cargo's and rustup's: where things are and how to build.
        "CARGO",
        "CARGO_HOME",
        "CARGO_MANIFEST_DIR",
        "CARGO_MANIFEST_PATH",
        "CARGO_PKG_NAME",
        "CARGO_PKG_VERSION",
        "CARGO_PKG_VERSION_MAJOR",
        "CARGO_PKG_VERSION_MINOR",
        "CARGO_PKG_VERSION_PATCH",
        "CARGO_PKG_VERSION_PRE",
        "CARGO_PKG_AUTHORS",
        "CARGO_PKG_DESCRIPTION",
        "CARGO_PKG_HOMEPAGE",
        "CARGO_PKG_REPOSITORY",
        "CARGO_PKG_LICENSE",
        "CARGO_PKG_LICENSE_FILE",
        "CARGO_PKG_RUST_VERSION",
        "CARGO_PKG_README",
        "CARGO_CRATE_NAME",
        "CARGO_BIN_NAME",
        "CARGO_PRIMARY_PACKAGE",
        "CARGO_TARGET_DIR",
        "CARGO_TARGET_TMPDIR",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTDOC",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_BUILD_INCREMENTAL",
        "CARGO_BUILD_DEP_INFO_BASEDIR",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_RUSTC_CURRENT_DIR",
        "CARGO_CFG_TARGET_ARCH",
        "CARGO_CFG_TARGET_OS",
        "CARGO_CFG_TARGET_FAMILY",
        "CARGO_CFG_TARGET_ENV",
        "CARGO_CFG_TARGET_VENDOR",
        "CARGO_CFG_TARGET_ABI",
        "CARGO_CFG_TARGET_ENDIAN",
        "CARGO_CFG_TARGET_POINTER_WIDTH",
        "CARGO_CFG_TARGET_FEATURE",
        "CARGO_CFG_PANIC",
        "CARGO_CFG_UNIX",
        "CARGO_CFG_WINDOWS",
        "CARGO_CFG_DEBUG_ASSERTIONS",
        "CARGO_CFG_TEST",
        "CARGO_CFG_PROC_MACRO",
        "CARGO_CFG_FEATURE",
        "CARGO_JOB_MESSAGE_PIPE",
        "CARGO_TERM_COLOR",
        "CARGO_TERM_PROGRESS_WHEN",
        "CARGO_TERM_VERBOSE",
        "CARGO_TERM_QUIET",
        "CARGO_HTTP_CAINFO",
        "CARGO_HTTP_CHECK_REVOKE",
        "CARGO_HTTP_MULTIPLEXING",
        "CARGO_HTTP_SSL_VERSION",
        "CARGO_NET_OFFLINE",
        "CARGO_NET_GIT_FETCH_WITH_CLI",
        "CARGO_NET_RETRY",
        "CARGO_NET_TLS_VERIFY_HINT",
        "CARGO_CACHE_RUSTC_INFO",
        "CARGO_INCREMENTAL",
        "CARGO_PROFILE_DEV_DEBUG",
        "CARGO_PROFILE_RELEASE_DEBUG",
        "CARGO_MAKEFLAGS",
        "CARGO_FEATURE_",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTC",
        "RUSTDOC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTC_LINKER",
        "RUSTFLAGS",
        "RUSTDOCFLAGS",
    ];
    const PREFIXES: &[&str] = &[
        "LC_",
        "RUST",
        "CC_",
        "CXX_",
        "AR_",
        "CFLAGS_",
        "CXXFLAGS_",
        "PKG_CONFIG",
        "CLICOLOR",
        "NIX_",
    ];
    NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// A working sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    SandboxExec,
    Bwrap(PathBuf),
}

impl Kind {
    /// As records name it.
    pub fn name(&self) -> &'static str {
        match self {
            Kind::SandboxExec => "sandbox-exec",
            Kind::Bwrap(_) => "bwrap",
        }
    }
}

/// The sandbox mode for one tool, and where it was set, for records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub mode: SandboxMode,
    /// `--sandbox` (or `--no-sandbox`) rather than `project-tools.toml`.
    pub from_cli: bool,
    /// The line in `project-tools.toml` of the setting that applied; none for the default.
    pub line: Option<usize>,
}

/// The sandbox to build `tool` in under `choice`: none when the mode is off, or when it's
/// auto and this machine has no working sandbox (with a note and a `sandbox-missing`
/// record). Fails under `require` without one. The probe runs once per run.
pub fn choose(tool: &str, choice: &Choice) -> Result<Option<Kind>> {
    if choice.mode == SandboxMode::Off {
        output::note(format!("note: not sandboxing {tool} (sandbox is off)"));
        return Ok(None);
    }
    decide(tool, choice, probe())
}

/// The sandbox this machine has, or why there's none; checked once per run.
pub fn probe() -> &'static std::result::Result<Kind, String> {
    static PROBE: OnceLock<std::result::Result<Kind, String>> = OnceLock::new();
    PROBE.get_or_init(available)
}

/// `choose` with the probe's result passed in.
fn decide(
    tool: &str,
    choice: &Choice,
    probe: &std::result::Result<Kind, String>,
) -> Result<Option<Kind>> {
    let why = match (probe, choice.mode) {
        (_, SandboxMode::Off) => return Ok(None),
        (Ok(kind), _) => return Ok(Some(kind.clone())),
        (Err(why), _) => why,
    };
    if choice.mode == SandboxMode::Require {
        let set = if choice.from_cli {
            "--sandbox require"
        } else {
            "sandbox = \"require\""
        };
        bail!("a build sandbox is required ({set}), but {why}");
    }
    let message =
        format!("no build sandbox ({why}); build scripts run with network and write access");
    output::note(format!("note: {tool}: {message}"));
    output::emit(Record::SandboxMissing {
        tool: tool.to_string(),
        file: crate::project::CONFIG_FILE.to_string(),
        line: choice.line.filter(|_| !choice.from_cli),
        message,
    });
    Ok(None)
}

/// `cmd` to run in the sandbox `kind`, with `tmp` as its temp directory.
pub fn wrap(cmd: Command, kind: &Kind, writable: &Writable, tmp: &Path) -> Result<Command> {
    let writable = resolve(writable, tmp)?;
    let tmp = tmp.canonicalize()?;
    let cwd = match cmd.get_current_dir() {
        Some(d) => d.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let readable = readable_here(&cwd, &writable);
    let mut out = match kind {
        Kind::SandboxExec => {
            let mut c = Command::new(SANDBOX_EXEC);
            c.arg("-p").arg(seatbelt_profile(&writable, &readable));
            c
        }
        Kind::Bwrap(bwrap) => {
            let mut c = Command::new(bwrap);
            c.args(bwrap_args(&writable, &readable)).arg("--");
            c
        }
    };
    out.arg(cmd.get_program()).args(cmd.get_args());
    out.env_clear();
    for (key, value) in std::env::vars_os() {
        if key.to_str().is_some_and(keeps_env) {
            out.env(key, value);
        }
    }
    // What the build command sets itself is ours, and stays.
    for (key, value) in cmd.get_envs() {
        match value {
            Some(v) => out.env(key, v),
            None => out.env_remove(key),
        };
    }
    if let Some(dir) = cmd.get_current_dir() {
        out.current_dir(dir);
    }
    out.env("TMPDIR", tmp);
    Ok(out)
}

/// The writable places with links resolved, as the sandboxes compare real paths; the
/// directories and files are created first.
fn resolve(writable: &Writable, tmp: &Path) -> Result<Writable> {
    let mut dirs = Vec::new();
    for d in writable.dirs.iter().map(PathBuf::as_path).chain([tmp]) {
        fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        dirs.push(d.canonicalize()?);
    }
    let mut files = Vec::new();
    for f in &writable.files {
        if !f.exists() {
            fs::write(f, "").with_context(|| format!("creating {}", f.display()))?;
        }
        files.push(f.canonicalize()?);
    }
    Ok(Writable { dirs, files })
}

/// The sandbox this machine has, after checking that it runs.
fn available() -> std::result::Result<Kind, String> {
    match std::env::consts::OS {
        "macos" => {
            if !Path::new(SANDBOX_EXEC).is_file() {
                return Err(format!("{SANDBOX_EXEC} isn't there"));
            }
            let mut probe = Command::new(SANDBOX_EXEC);
            probe.args(["-p", "(version 1)(allow default)", "/usr/bin/true"]);
            works(probe, "sandbox-exec").map(|()| Kind::SandboxExec)
        }
        "linux" => {
            let bwrap = process::which("bwrap").ok_or("bwrap isn't on PATH")?;
            let mut probe = Command::new(&bwrap);
            // The same base a build gets: a flag that doesn't work here must be found now.
            probe.args(BWRAP_BASE).args(["--", "true"]);
            works(probe, "bwrap").map(|()| Kind::Bwrap(bwrap))
        }
        os => Err(format!("there's none for {os}")),
    }
}

fn works(mut probe: Command, name: &str) -> std::result::Result<(), String> {
    match probe.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(format!(
            "{name} doesn't work here: {}",
            process::error_line(&String::from_utf8_lossy(&out.stderr))
        )),
        Err(e) => Err(format!("{name} doesn't start: {e}")),
    }
}

/// A Seatbelt profile: everything allowed but the network, Apple Events, writes outside
/// `writable` (and `/dev`, for `/dev/null` and the terminal; raw disks and memory devices
/// stay unwritable), and reading the home directory beyond `readable`. Later rules win.
/// Looking up files (metadata) stays allowed, so paths through the home directory still
/// resolve.
fn seatbelt_profile(writable: &Writable, readable: &Readable) -> String {
    let mut reads = String::new();
    if let Some(home) = &readable.home {
        reads.push_str(&format!(
            "(deny file-read-data (subpath {}))\n",
            sbpl_string(home)
        ));
        let allow: Vec<String> = readable
            .dirs
            .iter()
            .map(|d| format!("(subpath {})", sbpl_string(d)))
            .chain(
                readable
                    .files
                    .iter()
                    .map(|f| format!("(literal {})", sbpl_string(f))),
            )
            // A directory as a literal: its names, not its files.
            .chain(
                readable
                    .cwd
                    .iter()
                    .flat_map(|c| c.ancestors())
                    .take_while(|d| d.starts_with(home))
                    .map(|d| format!("(literal {})", sbpl_string(d))),
            )
            .collect();
        if !allow.is_empty() {
            reads.push_str(&format!(
                "(allow file-read-data\n  {})\n",
                allow.join("\n  ")
            ));
        }
        if !readable.hidden.is_empty() {
            let hidden: Vec<String> = readable
                .hidden
                .iter()
                .map(|f| format!("(literal {})", sbpl_string(f)))
                .collect();
            reads.push_str(&format!(
                "(deny file-read-data\n  {})\n",
                hidden.join("\n  ")
            ));
        }
    }
    let mut allow = vec![format!("(subpath {})", sbpl_string(Path::new("/dev")))];
    allow.extend(
        writable
            .dirs
            .iter()
            .map(|d| format!("(subpath {})", sbpl_string(d))),
    );
    allow.extend(
        writable
            .files
            .iter()
            .map(|f| format!("(literal {})", sbpl_string(f))),
    );
    format!(
        "(version 1)\n(allow default)\n(deny network*)\n(deny appleevent-send)\n{reads}(deny file-write*)\n(allow file-write*\n  {})\n(deny file-write*\n  (regex #\"^/dev/(r?disk|kmem|mem)\"))\n",
        allow.join("\n  ")
    )
}

/// `path` as a Seatbelt string literal.
fn sbpl_string(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The base of every bwrap run: the system read-only, a fresh `/dev` and `/proc`, no
/// network, its own pid namespace, a new session (no terminal signals), and ending when we
/// do.
const BWRAP_BASE: &[&str] = &[
    "--ro-bind",
    "/",
    "/",
    "--dev",
    "/dev",
    "--proc",
    "/proc",
    "--unshare-net",
    "--unshare-pid",
    "--new-session",
    "--die-with-parent",
];

/// bwrap's arguments: the whole system read-only, a fresh `/dev`, no network, the home
/// directory replaced by an empty one with `readable` bound back read-only, and `writable`
/// bound writable in place.
fn bwrap_args(writable: &Writable, readable: &Readable) -> Vec<OsString> {
    let mut args: Vec<OsString> = BWRAP_BASE.iter().map(OsString::from).collect();
    if let Some(home) = &readable.home {
        args.extend([OsString::from("--tmpfs"), home.into()]);
        // Cargo runs from there, and finds its config from there up.
        if let Some(cwd) = &readable.cwd {
            args.extend([OsString::from("--dir"), cwd.into()]);
            args.extend([OsString::from("--chdir"), cwd.into()]);
        }
        // bwrap fails on a source that isn't there.
        for p in readable
            .dirs
            .iter()
            .chain(&readable.files)
            .filter(|p| p.exists())
        {
            args.extend([OsString::from("--ro-bind"), p.into(), p.into()]);
        }
        for p in readable.hidden.iter().filter(|p| p.exists()) {
            args.extend([OsString::from("--ro-bind"), "/dev/null".into(), p.into()]);
        }
    }
    for p in writable.dirs.iter().chain(&writable.files) {
        args.extend([OsString::from("--bind"), p.into(), p.into()]);
    }
    args
}

#[cfg(test)]
#[path = "sandbox_test.rs"]
mod tests;
