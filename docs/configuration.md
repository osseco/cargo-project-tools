# Configuration

`project-tools.toml` at the project root, an `audit-ignore.toml` per tool, and optionally a [`self-audit-ignore.toml`](#advisories-against-cargo-project-tools-itself). When the tool edits `project-tools.toml`, your comments stay. Outside the project, `~/.cargo-project-tools/config.toml` sets where [`self-update`](#self-update-source) gets releases.

## project-tools.toml

```toml
[settings]
sfw = "auto"                 # "auto", "require" or "off"
advisory-db-max-age = "1d"   # optional; hours ("12h") or days ("1d")
targets = ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]   # optional; all when unset

[build]
profile = "release"
sandbox = "auto"             # "auto", "require" or "off"

[build.sandbox-os]           # optional; per operating system
macos = "require"
windows = "off"

[build.profile-settings]     # applied to every tool
strip = "symbols"
lto = "thin"
codegen-units = 1

[tool.cargo-nextest]
version = "0.9.80"

[tool.cargo-nextest.build.profile-settings]
panic = "unwind"             # per-tool override
```

`add`, `update` and `remove` maintain the `[tool.*]` entries. You edit `[settings]` and `[build]`.

### targets

The target triples tools are [reviewed](build-review.md), audited and installed for. Only build scripts, proc macros and dependencies used on these targets need approval, and `audit` checks only those dependencies. `install` refuses to build on a machine, or with a `--target`, that isn't listed; `--approve-target` adds it here. Outside a terminal, for example in CI, add a runner's target where you review instead, and commit this file. Without `targets`, every target counts.

`[tool.<name>].targets` replaces the list for one tool, for example a tool you only run in Linux CI.

### [build]

| Key | Meaning |
| --- | --- |
| `profile` | Cargo profile to build with |
| `target` | Target triple |
| `rustflags` | List of extra `rustflags` |
| `profile-settings` | Profile keys applied to the build profile |
| `sandbox` | Build in an OS sandbox: `"auto"` (default), `"require"` or `"off"`. See [sandbox](#sandbox) |
| `sandbox-os` | `sandbox` for one operating system: `linux`, `macos`, `windows`, `freebsd`, … |

Allowed `profile-settings` keys: `inherits`, `opt-level`, `debug`, `strip`, `lto`, `codegen-units`, `panic`, `incremental`, `debug-assertions`, `overflow-checks`, `split-debuginfo`, `rpath`.

### [tool.\<name\>]

| Key | Meaning |
| --- | --- |
| `version` | The tool's version |
| `git`, `tag`, `rev`, `branch` | Git source (https only) |
| `features` | Features to enable; `audit` checks only what they build |
| `default-features` | `false` turns off default features; `audit` follows it too |
| `bins` | Binaries to install (default: all) |
| `targets` | Replaces [`[settings].targets`](#targets) for this tool |
| `build` | A `[build]` table for this tool only; its keys override the global ones |
| `dependency-overrides` | Version requirements that replace the tool's own on its dependencies. See [dependency-overrides](#dependency-overrides) |

Changing any of these makes `install` rebuild the tool.

### dependency-overrides

A tool can pin a dependency so tightly that no lock gets past a vulnerable version, for example `zip = "=2.4.0"`, and `update` can't move it. Replace that requirement on your side until the tool's maintainer does:

```toml
[tool.cargo-example.dependency-overrides]
zip = "=2.4.1"               # package name = version requirement
```

Then move the lock with `cargo project-tools update cargo-example zip`.

- Every command that reads a configured tool's manifest applies it the same way: `update`, `inspect`, `audit`, `review`, `check`, `install` and `verify --repair`. The tool's `Cargo.toml` is edited in its checkout under `.project-tools/targets`, never in your project. `add` comes first, so add the override after it.
- It replaces the requirement everywhere the tool's package lists the dependency: normal, build and dev dependencies, `[target.*]` tables, and renamed entries by their `package`. A dependency inherited with `workspace = true` is replaced in the workspace's `[workspace.dependencies]`, so for the whole workspace.
- It fails when the tool doesn't depend on that package, or takes it from git or a path, with no version to replace. A new release that drops the dependency fails the same way: remove the override.
- `install` still passes `--locked`, so a lock that doesn't fit the overridden requirement is refused until you `update`. The build review is unchanged: the override changes which versions fit, not what code is reviewed.
- Adding, changing or removing an override rebuilds the tool. `install` names the overrides when it builds, in a note and in the `built` [JSON record](commands.md#json-output).

The new requirement is yours to vouch for: it builds the tool with versions its maintainer didn't pick. Remove it once a release of the tool allows the fixed version.

A tool named `cargo-auditable` is special: once it's added, every other tool is built with it, so its binaries carry their crate versions. See [Auditable binaries](how-it-works.md#auditable-binaries).

## sfw

Package downloads (`add`, `update`, `install`, `audit`) can run through [Socket Firewall Free](https://docs.socket.dev/docs/socket-firewall-free), which blocks known malicious packages.

| `settings.sfw` | Behavior |
| --- | --- |
| `"auto"` (default) | Use `sfw` when it's on `PATH`, otherwise carry on with a note (and an `sfw-missing` [JSON record](commands.md#json-output)) |
| `"require"` | Fail when `sfw` isn't on `PATH` |
| `"off"` | Never use `sfw` |

`--no-sfw` turns it off for one run. When you already run `sfw cargo project-tools …`, the tool detects the outer sfw and doesn't start a second one. `audit` runs under sfw because cargo downloads the tool's dependencies to work out which of them are built. `audit-db` doesn't start sfw: the advisory database isn't a package. `audit` and `install` fetch the database under sfw, and trust sfw's certificate through `SSL_CERT_FILE`.

On Windows, cargo checks certificate revocation through schannel, and sfw's local certificate has no revocation endpoint, so downloads fail with `the revocation status is unknown`. Turn the check off for cargo with `CARGO_HTTP_CHECK_REVOKE=false`, or `http.check-revoke = false` in your [cargo config](https://doc.rust-lang.org/cargo/reference/config.html#httpcheck-revoke). Certificate and hostname checks stay on.

## sandbox

`install` (and `verify --repair`) run the build in an OS sandbox, so build scripts and proc macros, which run during the build, can't reach the network, write outside the build, or read your home directory and environment beyond what the build needs. That's on top of the [build review](build-review.md), not instead of it.

| OS | Sandbox |
| --- | --- |
| macOS | `sandbox-exec` (Seatbelt), which ships with macOS |
| Linux | [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`), when it's on `PATH` and user namespaces are allowed |
| Others, Windows included | None |

In the sandbox, the build can write only to `.project-tools/targets/<tool>`: the build directory, with its own temp directory and a private install root (`install-root`) where `cargo install` puts the binaries and its records of them. After the build, `install` copies into `.project-tools/bin` only the tool's own binaries: those named by `bins`, or else the binary targets of its package, as regular files and never links. Anything else the build wrote stays in the private root, so one tool's build can't replace another tool's binaries, checksums or stamps. Your project, `.project-tools/bin`, `build-review.toml` and `CARGO_HOME` are read-only, and there's no network. The build needs none: it runs from the vendored sources.

Of your home directory, the build can read only:

- `CARGO_HOME` and `RUSTUP_HOME`, but not cargo's `credentials` and `credentials.toml`
- the toolchain (`rustc --print sysroot`)
- `PATH` entries inside it, for linkers and compilers installed there
- the tool's build directory
- the cargo config and `rust-toolchain` files cargo and rustup look for from the project root up

Everything else in it is hidden: on macOS, file contents can't be read, while names can still be looked up; on Linux, an empty directory is put in its place. A project outside your home directory, such as in CI, stays readable.

The build's environment keeps only what cargo, rustup, rustc, C compilers, linkers and pkg-config read: `PATH`, `HOME`, the locale, `SSL_CERT_FILE`, `SDKROOT`, `CC`, `CFLAGS` and the like, and anything starting with `CARGO_`, `RUSTUP_`, `RUST`, `CC_`, `PKG_CONFIG` or `NIX_`. Names containing `TOKEN`, `SECRET`, `PASSWORD` or `CREDENTIAL` are dropped even then. So `GITHUB_TOKEN`, `CARGO_REGISTRY_TOKEN` and cloud credentials never reach a build script. Only the build is sandboxed. Downloading, vendoring and resolving run before it, outside, and through [sfw](#sfw).

| `sandbox` | Behavior |
| --- | --- |
| `"auto"` (default) | Use the sandbox when this OS has one that works, otherwise build without it, with a note and a `sandbox-missing` [JSON record](commands.md#json-output) that names the tool and the setting |
| `"require"` | Fail when there's no working sandbox. On Windows that's always |
| `"off"` | Never use it |

`[build.sandbox-os]` sets it per operating system, by Rust's name for it (`std::env::consts::OS`), and wins over `sandbox`. For example, require it on macOS, use it when there on Linux, and don't look on Windows:

```toml
[build.sandbox-os]
macos = "require"
linux = "auto"
windows = "off"
```

A tool's own `[tool.<name>.build]` can set both too. `--sandbox auto|require|off` on `install`, `check` and `verify --repair` overrides all of them for one run (`--no-sandbox` still works as `--sandbox off`). Changing it doesn't rebuild a tool that's up to date.

`check` probes the sandbox with the mode in effect for each tool, also for tools that are up to date, and `install` probes before it downloads anything, so `require` fails before any work is done. The probe runs once per command. `install` prints `Building <tool> <version> in sandbox-exec` (or `without a sandbox`) and writes a `built` [JSON record](commands.md#json-output) per tool, with the `sandbox` it used.

A build script that needs the network, for example one that downloads a library, fails in the sandbox. Look at why in its review before you turn the sandbox off for that tool.

## advisory-db-max-age

How long `audit` and `install` use the advisory database before they check it again. It takes hours (`"12h"`) or days (`"1d"`), and defaults to `"1d"`. A check sends the stored ETag, so it costs one small request when nothing changed. `--update-db` and `audit-db update` check whatever the age. `install --offline` never checks.

## audit-ignore

`.project-tools/crates/<tool>/audit-ignore.toml` lists advisories you accept for that tool:

```toml
[[ignore]]
id = "RUSTSEC-2024-0001"     # or a CVE/GHSA alias
reason = "only affects a feature we don't enable"
expires = "2027-01-01"       # optional
```

`id` matches any advisory, including unmaintained, unsound and `git-source` warnings.

- `reason` is required.
- After `expires`, the ignore stops applying and `audit` reports the advisory again.
- `audit` warns about ignores that no longer match anything, so the list doesn't grow stale.

### Advisories against cargo-project-tools itself

`audit`, and the audit `install` runs first, also check cargo-project-tools and the `rustsec` library it's built with, and fail on a vulnerability in either. To keep CI running until you can move to a fixed release, accept it in `.project-tools/self-audit-ignore.toml`, in the same format:

```toml
[[ignore]]
id = "RUSTSEC-2027-0001"
reason = "we don't fetch untrusted advisory databases; upgrading after the next release"
expires = "2027-02-01"       # required here
```

`expires` is required in this file, so an ignore for the tool itself always ends. Commit the file with the rest of `.project-tools`.

## self-update source

`~/.cargo-project-tools/config.toml` (under `CARGO_PROJECT_TOOLS_HOME` when set) tells the [`self-*` commands](commands.md#managing-cargo-project-tools-itself) where releases come from and who must have signed them. It's optional; without it, releases come from this repository.

```toml
repo = "acme/cargo-project-tools"
# signer = "https://github.com/acme/cargo-project-tools/.github/workflows/release.yml@refs/heads/main"
```

| Key | Meaning |
| --- | --- |
| `repo` | GitHub repository as `owner/name`. Default: `osseco/cargo-project-tools` |
| `signer` | The cosign certificate identity every download must be signed by (https only). Default: `release.yml` on `main` of `repo` |

A fork sets `repo`, and `signer` only when its release workflow isn't `release.yml` on `main`. `self-list` prints the values in use.
