use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::checksum;
use crate::cli::BuildArgs;
use crate::config::{Build, SandboxMode, Tool};
use crate::graph;
use crate::lock;
use crate::output::{self, Record, say};
use crate::process;
use crate::project::Project;
use crate::review;
use crate::sandbox;
use crate::sanitize::shown_line;
use crate::source::registry::sha256_hex as registry_hash;
use crate::source::{self, Dest, Origin};
use crate::toml_line;
use crate::vendor;

/// Where stamps lived before they moved to `bin/.stamps`.
const OLD_STAMP: &str = ".install-stamp.json";

/// The tool that, once installed, embeds the dependency list in the other tools' binaries.
pub const AUDITABLE: &str = "cargo-auditable";

/// What an installation was built from; a different stamp means rebuild.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Stamp {
    key: String,
    bins: Vec<String>,
}

/// What `check` leaves in `targets/<tool>` for a tool that passed: its source and vendored
/// dependencies, before any review decision is applied to them. `install` builds from these
/// instead of fetching again, so after `check` it needs neither the network nor
/// `CARGO_HOME`. Decisions are applied in place, so it's used once.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Prepared {
    key: String,
    /// Relative to `targets/<tool>/src`.
    workspace_root: PathBuf,
    package_dir: PathBuf,
    version: String,
    commit: Option<String>,
    checksum: Option<String>,
    /// sha256 of `vendor-config.toml`; none when the tool has no dependencies.
    vendor_config: Option<String>,
}

const PREPARED: &str = "prepared.json";

/// The stamp key, and this program's version: another version may lay out the source or
/// vendor directory differently.
fn prepared_key(stamp_key: &str) -> String {
    registry_hash(format!("{}\0{stamp_key}", env!("CARGO_PKG_VERSION")).as_bytes())
}

fn write_prepared(
    target_dir: &Path,
    key: &str,
    checkout: &source::Checkout,
    vendored: &vendor::Vendored,
) -> Result<()> {
    let rel = |p: &Path| {
        p.strip_prefix(&checkout.root)
            .map(Path::to_path_buf)
            .with_context(|| format!("{} is outside the checkout", p.display()))
    };
    let vendor_config = match vendored.config_args.as_slice() {
        [] => None,
        [_, path] => Some(registry_hash(&fs::read(path)?)),
        _ => bail!("unexpected vendor config arguments"),
    };
    let prepared = Prepared {
        key: key.to_string(),
        workspace_root: rel(&checkout.workspace_root)?,
        package_dir: rel(&checkout.package_dir)?,
        version: checkout.version.clone(),
        commit: checkout.commit.clone(),
        checksum: checkout.checksum.clone(),
        vendor_config,
    };
    fs::write(
        target_dir.join(PREPARED),
        serde_json::to_string_pretty(&prepared)?,
    )?;
    Ok(())
}

/// What `check` prepared, when it's for `key` and still as `check` left it.
fn read_prepared(
    target_dir: &Path,
    key: &str,
    lock_text: &str,
) -> Option<(source::Checkout, vendor::Vendored)> {
    let p: Prepared =
        serde_json::from_str(&fs::read_to_string(target_dir.join(PREPARED)).ok()?).ok()?;
    let inside = |rel: &Path| {
        rel.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    };
    if p.key != key || !inside(&p.workspace_root) || !inside(&p.package_dir) {
        return None;
    }
    let root = target_dir.join("src");
    let checkout = source::Checkout::kept(
        root.clone(),
        root.join(&p.workspace_root),
        root.join(&p.package_dir),
        p.version,
        p.commit,
        p.checksum,
    );
    if !checkout.manifest_path().is_file()
        || fs::read_to_string(checkout.lock_path()).ok()? != lock_text
    {
        return None;
    }
    let dir = target_dir.join("vendor");
    let config = target_dir.join("vendor-config.toml");
    let config_args = match p.vendor_config {
        None => Vec::new(),
        Some(hash) => {
            if !dir.is_dir() || registry_hash(&fs::read(&config).ok()?) != hash {
                return None;
            }
            vec!["--config".into(), config.to_string_lossy().into_owned()]
        }
    };
    Some((checkout, vendor::Vendored { dir, config_args }))
}

fn forget_prepared(target_dir: &Path) -> Result<()> {
    let path = target_dir.join(PREPARED);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// What to do with `bin/<tool>.sha256` after building.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Checksums {
    /// Record the new binaries.
    Write,
    /// The new binaries must match what's recorded (`verify --repair`).
    Expect,
}

/// How far `install` goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Review, then build and install.
    Install,
    /// Check the build review, then stop: build and write nothing (`check`).
    Check,
    /// Review, then stop before building (`review`).
    Review,
    /// Show how changed build-time code differs from what was recorded, then stop
    /// (`review --diff`).
    Diff,
}

/// How `install` treats a tool beyond its build settings.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// Rebuild even when the stamp is up to date.
    pub force: bool,
    /// Record new or changed build-time code in the review file.
    pub auto_approve: bool,
    /// Decisions named on the command line (`review --approve` and the like).
    pub picks: &'a [review::Pick],
    /// Decisions carried over from other review files (`review --from`).
    pub from: &'a review::KnownMap,
    pub stage: Stage,
    pub checksums: Checksums,
    /// The targets build-time code is reviewed for; all when `None`.
    pub targets: Option<&'a [String]>,
    /// cargo-auditable, when it's a tool: the other tools are built with it.
    pub auditable: Option<&'a Tool>,
}

/// Cargo only fingerprints files of path packages, so after an override or strip in vendored
/// sources changes it would reuse stale builds. Remove the build output when the applied
/// changes differ from last time; `src`, `vendor` and its config stay.
fn clean_if_changed(target_dir: &Path, changes: &str) -> Result<()> {
    let marker = target_dir.join("review-changes");
    let previous = fs::read_to_string(&marker).unwrap_or_default();
    if previous == changes {
        return Ok(());
    }
    for entry in fs::read_dir(target_dir)? {
        let entry = entry?;
        let keep = matches!(
            entry.file_name().to_str(),
            Some("src" | "vendor" | "vendor-config.toml")
        );
        if !keep {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    }
    fs::write(marker, changes)?;
    Ok(())
}

/// The tool's feature selection as cargo arguments.
pub fn feature_args(tool: &Tool) -> Vec<String> {
    feature_flags(&tool.features, tool.default_features != Some(false))
}

/// `features` and `default_features` as cargo arguments.
pub fn feature_flags(features: &[String], default_features: bool) -> Vec<String> {
    let mut out = Vec::new();
    for f in features {
        out.extend(["--features".into(), f.clone()]);
    }
    if !default_features {
        out.push("--no-default-features".into());
    }
    out
}

/// `cargo install` arguments derived from the tool, its build settings and CLI flags.
/// The build's `--config` values that can change what cargo resolves and builds:
/// `build.rustflags` (a `--cfg` turns on platform-specific dependencies) and the user's own
/// `--config`. The build review and the audit resolve with them too, so they see what the
/// build builds.
pub fn resolve_config(build: &Build, extra: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(flags) = &build.rustflags {
        let arr: toml::Value = flags.clone().into();
        out.extend(["--config".into(), format!("build.rustflags={arr}")]);
    }
    for c in extra {
        out.extend(["--config".into(), c.clone()]);
    }
    out
}

pub fn cargo_args(tool: &Tool, build: &Build, args: &BuildArgs) -> Vec<String> {
    let mut out = feature_args(tool);
    for b in &tool.bins {
        out.extend(["--bin".into(), b.clone()]);
    }

    let profile = if args.debug {
        "dev".to_string()
    } else {
        args.profile
            .clone()
            .or_else(|| build.profile.clone())
            .unwrap_or_else(|| "release".into())
    };
    out.extend(["--profile".into(), profile.clone()]);
    for (key, value) in &build.profile_settings {
        out.extend([
            "--config".into(),
            format!("profile.{profile}.{key}={value}"),
        ]);
    }
    if let Some(t) = args.target.as_ref().or(build.target.as_ref()) {
        out.extend(["--target".into(), t.clone()]);
    }
    out.extend(resolve_config(build, &args.config));
    if let Some(j) = &args.jobs {
        out.extend(["--jobs".into(), j.clone()]);
    }
    for (on, flag) in [
        (args.offline, "--offline"),
        (args.frozen, "--frozen"),
        (args.quiet, "--quiet"),
        (args.keep_going, "--keep-going"),
        (args.timings, "--timings"),
    ] {
        if on {
            out.push(flag.into());
        }
    }
    for _ in 0..args.verbose {
        out.push("--verbose".into());
    }
    if let Some(c) = &args.color {
        out.extend(["--color".into(), c.clone()]);
    }
    out
}

/// `args` without a `--target`, for a build this machine runs.
fn host_only(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        if a == "--target" {
            args.next();
        } else {
            out.push(a);
        }
    }
    out
}

/// Flags that don't change the output and so stay out of the stamp.
fn affects_output(arg: &str) -> bool {
    !matches!(
        arg,
        "--offline" | "--frozen" | "--quiet" | "--keep-going" | "--timings" | "--verbose"
    )
}

/// `review` is `review::file_digest`: a changed decision rebuilds the tool.
fn stamp_key(
    name: &str,
    tool: &Tool,
    lock_text: &str,
    review: &str,
    cargo_args: &[String],
    targets: Option<&[String]>,
) -> String {
    stamp_key_on(
        name,
        tool,
        lock_text,
        review,
        cargo_args,
        targets,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// The stamp sits in `bin/`, which may be restored from a cache built elsewhere, so the
/// platform is part of the key.
#[allow(clippy::too_many_arguments)]
fn stamp_key_on(
    name: &str,
    tool: &Tool,
    lock_text: &str,
    review: &str,
    cargo_args: &[String],
    targets: Option<&[String]>,
    os: &str,
    arch: &str,
) -> String {
    let mut parts = vec![
        name.to_string(),
        os.to_string(),
        arch.to_string(),
        tool.version.clone(),
        tool.git.clone().unwrap_or_default(),
        tool.rev.clone().unwrap_or_default(),
        tool.tag.clone().unwrap_or_default(),
        tool.branch.clone().unwrap_or_default(),
        registry_hash(lock_text.as_bytes()),
        review.to_string(),
        // What the review covered: changing it must review again.
        targets.map_or_else(|| "all".to_string(), |t| t.join(",")),
    ];
    // Only when set, so tools without overrides keep their keys.
    for (dep, req) in &tool.dependency_overrides {
        parts.push(format!("override {dep}={req}"));
    }
    let mut skip_next = false;
    for a in cargo_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--jobs" || a == "--color" {
            skip_next = true;
            continue;
        }
        if affects_output(a) {
            parts.push(a.clone());
        }
    }
    registry_hash(parts.join("\0").as_bytes())
}

/// `key` for a tool built with cargo-auditable: its version and lock decide what gets
/// embedded. Known before it's built, so what `check` prepares matches what `install`
/// builds. Without it, the key stays as it was.
fn wrapped_key(key: String, auditable: Option<&str>) -> String {
    match auditable {
        Some(id) => registry_hash(format!("{key}\0{AUDITABLE}\0{id}").as_bytes()),
        None => key,
    }
}

/// What identifies the cargo-auditable that builds the other tools.
fn auditable_id(project: &Project, auditable: &Tool) -> Result<String> {
    let lock_path = project.lock_path(AUDITABLE);
    let lock = fs::read_to_string(&lock_path)
        .with_context(|| format!("reading {}", lock_path.display()))?;
    Ok(format!(
        "{}\0{}",
        auditable.version,
        registry_hash(lock.as_bytes())
    ))
}

/// Copy the installed cargo-auditable into `dir`, where the sandboxed build can run it, and
/// check the copy against its recorded checksum.
fn wrapper_in(project: &Project, dir: &Path) -> Result<PathBuf> {
    let name = format!("{AUDITABLE}{}", std::env::consts::EXE_SUFFIX);
    let recorded = checksum::read(project, AUDITABLE)
        .ok()
        .and_then(|bins| bins.into_iter().find(|(bin, _)| *bin == name))
        .map(|(_, sha)| sha)
        .with_context(|| {
            format!("{AUDITABLE} isn't installed; run `cargo project-tools install {AUDITABLE}`")
        })?;
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    copy_bins(&project.bin_dir(), dir, std::slice::from_ref(&name), true)?;
    let wrapper = dir.join(&name);
    if checksum::file_sha256(&wrapper)? != recorded {
        bail!(
            "{} doesn't match its checksum; run `cargo project-tools verify --repair {AUDITABLE}`",
            project.bin_dir().join(&name).display()
        );
    }
    Ok(wrapper)
}

fn read_stamp(path: &Path) -> Option<Stamp> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// The binaries `install` last put in `bin` for `name`, from its stamp. The stamp may come
/// from a cache, so its names are checked like a checksum file's.
pub fn installed_bins(project: &Project, name: &str) -> Result<Vec<String>> {
    let Some(stamp) = read_stamp(&project.stamp_path(name)) else {
        return Ok(Vec::new());
    };
    for bin in &stamp.bins {
        checksum::check_name(bin)?;
    }
    Ok(stamp.bins)
}

/// The file names the build of `name` may put in `bin`: the `bins` the tool names, or else
/// every binary target of its package. Read with `cargo metadata --no-deps`, which resolves,
/// compiles and runs nothing. Anything else the build writes stays in its private root.
fn expected_bins(
    name: &str,
    tool: &Tool,
    checkout: &source::Checkout,
    cargo_args: &[String],
) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        manifest_path: PathBuf,
        targets: Vec<Target>,
    }
    #[derive(Deserialize)]
    struct Target {
        name: String,
        kind: Vec<String>,
    }
    let manifest = checkout.manifest_path();
    let mut cmd = process::cargo();
    cmd.args([
        "metadata",
        "--no-deps",
        "--offline",
        "--format-version",
        "1",
        "--manifest-path",
    ])
    .arg(&manifest);
    let meta: Metadata =
        serde_json::from_str(&process::output(&mut cmd).context("reading the tool's targets")?)?;
    let manifest = manifest.canonicalize()?;
    let pkg = meta
        .packages
        .into_iter()
        .find(|p| p.name == name && p.manifest_path.canonicalize().ok() == Some(manifest.clone()))
        .with_context(|| format!("cargo metadata doesn't list the package {name}"))?;
    let targets: Vec<String> = pkg
        .targets
        .into_iter()
        .filter(|t| t.kind.iter().any(|k| k == "bin"))
        .map(|t| t.name)
        .collect();
    let names = if tool.bins.is_empty() {
        targets
    } else {
        if let Some(b) = tool.bins.iter().find(|b| !targets.contains(b)) {
            bail!("{name} has no binary `{}`", shown_line(b));
        }
        tool.bins.clone()
    };
    // They become file names in `bin`.
    if let Some(n) = names.iter().find(|n| {
        n.is_empty()
            || n.starts_with('.')
            || n.contains(['/', '\\'])
            || (cfg!(windows) && crate::config::reserved_component(n))
    }) {
        bail!("refusing the binary name `{}`", shown_line(n));
    }
    let target = cargo_args
        .iter()
        .position(|a| a == "--target")
        .and_then(|i| cargo_args.get(i + 1))
        .map(String::as_str);
    let suffix = exe_suffix(target);
    Ok(names.into_iter().map(|n| format!("{n}{suffix}")).collect())
}

/// What cargo appends to a binary's name when building for `target` (the host when `None`).
fn exe_suffix(target: Option<&str>) -> &'static str {
    match target {
        None => std::env::consts::EXE_SUFFIX,
        Some(t) if t.contains("windows") => ".exe",
        Some(t) if t.starts_with("wasm") => ".wasm",
        Some(_) => "",
    }
}

/// Copy the binaries in `names` from the build's private `from` into `to`, each through a
/// temporary file and a rename. Only regular files are taken, never links. Those `names`
/// that the build didn't make are left out: features decide which binaries get built. With
/// `required`, every name must be there; otherwise at least one.
fn copy_bins(from: &Path, to: &Path, names: &[String], required: bool) -> Result<Vec<String>> {
    let dir = from
        .symlink_metadata()
        .with_context(|| format!("the build left no {}", from.display()))?;
    if !dir.is_dir() {
        bail!(
            "{} isn't a directory; refusing its binaries",
            from.display()
        );
    }
    fs::create_dir_all(to)?;
    let mut copied = Vec::new();
    for n in names {
        let src = from.join(n);
        let meta = match src.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if required {
                    bail!("the build made no {n}");
                }
                continue;
            }
            r => r.with_context(|| format!("reading {}", src.display()))?,
        };
        if !meta.is_file() {
            bail!("{} isn't a regular file; refusing it", src.display());
        }
        let mut file =
            fs::File::open(&src).with_context(|| format!("opening {}", src.display()))?;
        if !same_file(&meta, &file.metadata()?) {
            bail!("{} changed while it was copied; refusing it", src.display());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(to)?;
        std::io::copy(&mut file, &mut tmp)?;
        tmp.as_file().set_permissions(meta.permissions())?;
        tmp.persist(to.join(n))
            .with_context(|| format!("writing {}", to.join(n).display()))?;
        copied.push(n.clone());
    }
    if copied.is_empty() {
        bail!("the build made none of its binaries: {}", names.join(", "));
    }
    Ok(copied)
}

/// Whether the file opened is the one `lstat` saw, not something swapped in since.
#[cfg(unix)]
fn same_file(seen: &fs::Metadata, opened: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    seen.dev() == opened.dev() && seen.ino() == opened.ino()
}

#[cfg(not(unix))]
fn same_file(seen: &fs::Metadata, opened: &fs::Metadata) -> bool {
    opened.is_file() && seen.len() == opened.len()
}

/// Check, review or build one tool, as `opts.stage` says. Its errors name the tool.
pub fn install(
    project: &Project,
    name: &str,
    tool: &Tool,
    build: &Build,
    args: &BuildArgs,
    opts: Options,
) -> Result<()> {
    install_one(project, name, tool, build, args, opts).map_err(|e| {
        e.context(output::ForTool {
            tool: name.to_string(),
            tool_version: tool.version.clone(),
        })
    })
}

fn install_one(
    project: &Project,
    name: &str,
    tool: &Tool,
    build: &Build,
    args: &BuildArgs,
    opts: Options,
) -> Result<()> {
    let lock_path = project.lock_path(name);
    let lock_text = fs::read_to_string(&lock_path).with_context(|| {
        format!(
            "reading {}; add the tool with `cargo project-tools add`",
            lock_path.display()
        )
    })?;
    lock::check_root(&lock::parse(&lock_text)?, name, &tool.version)?;

    let mut cargo_args = cargo_args(tool, build, args);
    // Other builds run it as their wrapper, here.
    if name == AUDITABLE {
        cargo_args = host_only(cargo_args);
    }
    let review_digest = review::file_digest(project, name)?;
    // cargo-auditable doesn't wrap its own build: it does that in two stages.
    let auditable = match opts.auditable {
        Some(a) if name != AUDITABLE => Some(auditable_id(project, a)?),
        _ => None,
    };
    let key = wrapped_key(
        stamp_key(
            name,
            tool,
            &lock_text,
            &review_digest,
            &cargo_args,
            opts.targets,
        ),
        auditable.as_deref(),
    );
    let target_dir = project.target_dir(name);
    let stamp_path = project.stamp_path(name);
    let choice = sandbox_choice(project, name, tool, build, args);
    // `check` probes the sandbox even for a tool that's up to date: CI that requires one
    // learns it's missing before it has anything to build.
    if opts.stage == Stage::Check {
        sandbox::choose(name, &choice)?;
    }
    // The binaries, when they're what this lock, review and settings build.
    let current = read_stamp(&stamp_path)
        .filter(|stamp| {
            stamp.key == key
                && !stamp.bins.is_empty()
                && stamp
                    .bins
                    .iter()
                    .all(|b| project.bin_dir().join(b).is_file())
                && checksum::check(project, name).is_ok_and(|m| m.is_empty())
        })
        .map(|stamp| stamp.bins);
    // Approving reviews now, even when the binaries are current.
    if !opts.force
        && !opts.auto_approve
        && opts.picks.is_empty()
        && opts.from.is_empty()
        && let Some(bins) = &current
    {
        if matches!(opts.stage, Stage::Review | Stage::Diff) {
            // The stamp covers the lock and the review file it was built with.
            say!("{name} {} is up to date; nothing to review", tool.version);
        } else {
            say!("{name} {} is up to date", tool.version);
            // So CI can tell a cache hit built nothing, without comparing file times.
            output::emit(Record::UpToDate {
                tool: name.to_string(),
                tool_version: tool.version.clone(),
                bins: bins.clone(),
            });
        }
        return Ok(());
    }

    match opts.stage {
        Stage::Install => say!("Installing {name} {}", tool.version),
        Stage::Check => say!("Checking {name} {}", tool.version),
        Stage::Review => say!("Reviewing {name} {}", tool.version),
        Stage::Diff => say!("Comparing {name} {}", tool.version),
    }
    // Before anything is downloaded, so `require` without a sandbox fails early.
    let sandbox = match opts.stage {
        Stage::Install => sandbox::choose(name, &choice)?,
        _ => None,
    };
    // `review` applies decisions as it goes, so it always starts from a fresh copy.
    let prepared_key = prepared_key(&key);
    let prepared = match opts.stage {
        Stage::Install | Stage::Check => read_prepared(&target_dir, &prepared_key, &lock_text),
        Stage::Review | Stage::Diff => None,
    };
    let reused = prepared.is_some();
    let (checkout, vendored) = match prepared {
        Some(p) => {
            say!("Using the source and dependencies `check` prepared");
            p
        }
        None => {
            if opts.stage == Stage::Install && args.offline && current.is_some() {
                bail!(
                    "isn't prepared for an offline install; `check` skips tools that are up to \
                     date, so run `cargo project-tools check --force` first"
                );
            }
            if opts.stage == Stage::Install && args.offline {
                bail!(
                    "isn't prepared for an offline install; run `cargo project-tools check` with \
                     the same lock, settings and targets first"
                );
            }
            forget_prepared(&target_dir)?;
            let checkout = source::checkout(
                project,
                name,
                &Origin::of(tool),
                &tool.dependency_overrides,
                Dest::Fixed(target_dir.join("src")),
            )?;
            checkout.put_lock(&lock_path)?;
            let vendored = vendor::vendor(project, name, &checkout, args.offline, &[])?;
            (checkout, vendored)
        }
    };
    anyhow::ensure!(
        checkout.version == tool.version,
        "source of {name} is version {}, but project-tools.toml wants {}",
        checkout.version,
        tool.version
    );
    // Everything is vendored, so what was prepared needs no network.
    let offline = args.offline || reused;
    let features = feature_args(tool);
    let config = resolve_config(build, &args.config);
    let selection = graph::Selection {
        features: &features,
        targets: opts.targets,
        config: &config,
    };
    if opts.stage == Stage::Diff {
        return review::diff(project, name, selection, &checkout, &vendored, offline);
    }
    if opts.stage == Stage::Check {
        review::check_only(project, name, selection, &checkout, &vendored, offline)?;
        write_prepared(&target_dir, &prepared_key, &checkout, &vendored)?;
        // So CI knows `install --offline` has something to build.
        output::emit(Record::Prepared {
            tool: name.to_string(),
            tool_version: tool.version.clone(),
        });
        return Ok(());
    }
    // Decisions are applied in place from here on.
    forget_prepared(&target_dir)?;
    let changes = review::review(
        project,
        name,
        selection,
        &checkout,
        &vendored,
        offline,
        review::Approval::new(
            opts.auto_approve,
            opts.picks,
            opts.from,
            opts.stage == Stage::Review,
        ),
    )?;
    clean_if_changed(&target_dir, &changes)?;
    vendor::settle(&vendored)?;
    if opts.stage == Stage::Review {
        say!("{name} {}: build review done", tool.version);
        return Ok(());
    }
    // `--auto-approve` may have just written the review file.
    let key = wrapped_key(
        stamp_key(
            name,
            tool,
            &lock_text,
            &review::file_digest(project, name)?,
            &cargo_args,
            opts.targets,
        ),
        auditable.as_deref(),
    );

    // The tracking key contains the source path, so binaries from an earlier install are
    // owned by a "different" package: --force lets cargo replace them. Our stamp decides
    // whether to build at all.
    let bins = expected_bins(name, tool, &checkout, &cargo_args)?;
    let install_root = project.install_root(name);
    // Binaries from an earlier build must not pass for this one's.
    if install_root.exists() {
        fs::remove_dir_all(&install_root)
            .with_context(|| format!("removing {}", install_root.display()))?;
    }
    let sandbox_name = sandbox.as_ref().map_or("none", sandbox::Kind::name);
    let build_into = |root: &Path, wrapper: Option<&Path>| -> Result<()> {
        let cmd = build_command(
            &target_dir,
            root,
            &checkout.package_dir,
            &vendored.config_args,
            &cargo_args,
            wrapper,
        )?;
        run_build(name, tool, cmd, sandbox.as_ref(), &target_dir, reused)
    };
    if name == AUDITABLE {
        // It builds itself: a plain build first, whose binary then wraps the real one.
        let stage1 = target_dir.join("stage1");
        if stage1.exists() {
            fs::remove_dir_all(&stage1)
                .with_context(|| format!("removing {}", stage1.display()))?;
        }
        say!("Building {name} {} plain first", tool.version);
        build_into(&stage1, None)?;
        let wrapper = stage1
            .join("bin")
            .join(format!("{AUDITABLE}{}", std::env::consts::EXE_SUFFIX));
        if !wrapper.symlink_metadata().is_ok_and(|m| m.is_file()) {
            bail!("the plain build made no {}", wrapper.display());
        }
        say!("Rebuilding {name} {} with itself", tool.version);
        build_into(&install_root, Some(&wrapper))?;
    } else if auditable.is_some() {
        let wrapper = wrapper_in(project, &target_dir.join("auditable"))?;
        say!("Building {name} {} with {AUDITABLE}", tool.version);
        build_into(&install_root, Some(&wrapper))?;
    } else {
        build_into(&install_root, None)?;
    }

    let bins = copy_bins(
        &install_root.join("bin"),
        &project.bin_dir(),
        &bins,
        !tool.bins.is_empty(),
    )?;
    say!(
        "{name}: {} in {}",
        bins.join(", "),
        project
            .bin_dir()
            .strip_prefix(&project.root)
            .unwrap_or(&project.bin_dir())
            .display()
    );
    output::emit(Record::Built {
        tool: name.to_string(),
        tool_version: tool.version.clone(),
        sandbox: sandbox_name.to_string(),
        bins: bins.clone(),
        dependency_overrides: tool.dependency_overrides.clone(),
    });
    match opts.checksums {
        Checksums::Write => checksum::write(project, name, &bins)?,
        Checksums::Expect => expect_recorded(project, name, &bins)?,
    }
    if let Some(dir) = stamp_path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(
        &stamp_path,
        serde_json::to_string_pretty(&Stamp { key, bins })?,
    )?;
    let old = target_dir.join(OLD_STAMP);
    if old.exists() {
        fs::remove_file(&old).with_context(|| format!("removing {}", old.display()))?;
    }
    Ok(())
}

/// Run one build of `name`, in the sandbox when there is one. A failure gets a
/// `build-failed` record.
fn run_build(
    name: &str,
    tool: &Tool,
    cmd: Command,
    sandbox: Option<&sandbox::Kind>,
    target_dir: &Path,
    reused: bool,
) -> Result<()> {
    // What `cargo install` writes: the build, and a private root with the binaries and its
    // records of them. `bin` stays out of reach: another tool's binaries and checksums are
    // there.
    let writable = sandbox::Writable {
        dirs: vec![target_dir.to_path_buf()],
        files: Vec::new(),
    };
    let mut cmd = match sandbox {
        Some(kind) => {
            say!("Building {name} {} in {}", tool.version, kind.name());
            sandbox::wrap(cmd, kind, &writable, &target_dir.join("tmp"))?
        }
        None => {
            say!("Building {name} {} without a sandbox", tool.version);
            cmd
        }
    };
    if !tool.dependency_overrides.is_empty() {
        let list: Vec<String> = tool
            .dependency_overrides
            .iter()
            .map(|(dep, req)| format!("{dep} = \"{req}\""))
            .collect();
        output::note(format!(
            "note: {name} is built with its dependency overrides: {}",
            list.join(", ")
        ));
    }
    let sandbox_name = sandbox.map_or("none", sandbox::Kind::name);
    if let Err(e) = process::run(&mut cmd) {
        let Some(failed) = e.downcast_ref::<process::Failed>() else {
            // It didn't start: that error says why.
            return Err(e);
        };
        let mut why = match failed.code {
            Some(code) => format!("failed to build (cargo exit {code})"),
            None => "failed to build (cargo was ended by a signal)".to_string(),
        };
        // What `check` prepared had the review applied to it, so it can't be built again.
        if reused {
            why.push_str(
                "; what `check` prepared is used up, so run `check` again before an offline \
                 retry",
            );
        }
        // The command is long (the sandbox profile is part of it): its own field, and once
        // on stderr, rather than in every message.
        say!("  the build command was: {}", shown_line(&failed.command));
        output::emit(Record::BuildFailed {
            tool: name.to_string(),
            tool_version: tool.version.clone(),
            sandbox: sandbox_name.to_string(),
            exit_status: failed.code,
            prepared: reused,
            command: failed.command.clone(),
            message: format!("{name} {} {why}", tool.version),
        });
        bail!("{why}");
    }
    Ok(())
}

/// The `cargo install` that builds the tool in `package_dir`. With a `wrapper`, the
/// cargo-auditable binary at that path runs it as `cargo auditable install`.
fn build_command(
    target_dir: &Path,
    install_root: &Path,
    package_dir: &Path,
    vendor_args: &[String],
    cargo_args: &[String],
    wrapper: Option<&Path>,
) -> Result<Command> {
    let mut cmd = match wrapper {
        None => process::cargo(),
        Some(wrapper) => {
            // cargo-auditable runs `$CARGO` with the rest of its arguments.
            let cargo = process::cargo();
            let mut cmd = Command::new(wrapper);
            cmd.arg("auditable").env("CARGO", cargo.get_program());
            for (key, value) in cargo.get_envs() {
                if let Some(value) = value {
                    cmd.env(key, value);
                }
            }
            cmd
        }
    };
    process::git_ceiling(&mut cmd, target_dir)?;
    cmd.args(["install", "--locked", "--force"])
        .arg("--path")
        .arg(package_dir)
        .arg("--root")
        .arg(install_root)
        .arg("--target-dir")
        .arg(target_dir)
        .args(vendor_args)
        .args(cargo_args);
    // The build uses only the vendored sources: it never needs the network, so cargo is
    // told so, sandbox or not.
    if !cargo_args.iter().any(|a| a == "--offline") {
        cmd.arg("--offline");
    }
    // Cargo warns when the install root's `bin` isn't on PATH. Appended, so nothing there
    // takes the place of a system binary a build script runs.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<_> = std::env::split_paths(&path).collect();
    paths.push(install_root.join("bin"));
    cmd.env("PATH", std::env::join_paths(paths)?);
    Ok(cmd)
}

/// The sandbox mode for building `name`: `--sandbox` (or `--no-sandbox`), else the merged
/// `[build]` setting for this OS, with the line in project-tools.toml that set it.
fn sandbox_choice(
    project: &Project,
    name: &str,
    tool: &Tool,
    build: &Build,
    args: &BuildArgs,
) -> sandbox::Choice {
    let cli = if args.no_sandbox {
        Some(SandboxMode::Off)
    } else {
        args.sandbox
    };
    if let Some(mode) = cli {
        return sandbox::Choice {
            mode,
            from_cli: true,
            line: None,
        };
    }
    let os = std::env::consts::OS;
    let own = tool.build.as_ref();
    // As `Build::sandbox_for` picks: an OS entry first, the tool's own before the global one.
    let (path, key): (Vec<&str>, &str) = if own.is_some_and(|b| b.sandbox_os.contains_key(os)) {
        (vec!["tool", name, "build", "sandbox-os"], os)
    } else if build.sandbox_os.contains_key(os) {
        (vec!["build", "sandbox-os"], os)
    } else if own.is_some_and(|b| b.sandbox.is_some()) {
        (vec!["tool", name, "build"], "sandbox")
    } else {
        (vec!["build"], "sandbox")
    };
    let line = fs::read_to_string(project.config_path())
        .ok()
        .and_then(|text| toml_line::key_line(&text, &path, key));
    sandbox::Choice {
        mode: build.sandbox_for(os),
        from_cli: false,
        line,
    }
}

/// Fails, removing the tool's binaries so nothing unverified stays on PATH, when the
/// rebuilt binaries aren't the recorded ones.
fn expect_recorded(project: &Project, name: &str, bins: &[String]) -> Result<()> {
    let recorded = checksum::read(project, name)?;
    let mut problems: Vec<String> = checksum::check(project, name)?
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut built = bins.to_vec();
    built.sort();
    let mut expected: Vec<String> = recorded.iter().map(|(b, _)| b.clone()).collect();
    expected.sort();
    if built != expected {
        problems.push(format!(
            "built {} but {} were recorded",
            built.join(", "),
            expected.join(", ")
        ));
    }
    if problems.is_empty() {
        return Ok(());
    }
    for bin in built.iter().chain(&expected) {
        let path = project.bin_dir().join(bin);
        if path.is_file() {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    anyhow::bail!(
        "rebuild of {name} does not match its recorded checksum ({}); its binaries were removed",
        problems.join("; ")
    )
}

#[cfg(test)]
#[path = "install_test.rs"]
mod tests;
