use super::*;

use crate::review::{Action, review_item};

fn script_in(base: &Path, text: &str) -> Item {
    fs::create_dir_all(base).unwrap();
    fs::write(base.join("build.rs"), text).unwrap();
    Item {
        kind: Kind::BuildScript,
        package: "zstd-sys".into(),
        version: "2.0.0".into(),
        path: "build.rs".into(),
        hash: "new".into(),
        pin: Pin::Checksum("new-crate".into()),
        location: base.join("build.rs"),
        base: base.to_path_buf(),
        vendored: true,
        pulled: build_files::Pulled::default(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".into()),
        old: None,
    }
}

fn entry(item: &Item, hash: &str, pin: Pin) -> Entry {
    Entry {
        kind: item.kind,
        package: item.package.clone(),
        path: item.path.clone(),
        hash: hash.into(),
        pin,
        action: Action::Approve,
        file: None,
        line: None,
    }
}

#[test]
fn git_url_drops_the_reference_and_commit() {
    assert_eq!(
        git_url("git+https://github.com/cross-rs/cross?rev=abc#0123").as_deref(),
        Some("https://github.com/cross-rs/cross")
    );
    assert_eq!(
        git_url("git+https://example.com/r.git#0123").as_deref(),
        Some("https://example.com/r.git")
    );
    assert_eq!(git_url("registry+https://x"), None);
}

#[test]
fn the_old_crate_is_the_one_the_entry_names() {
    let tmp = tempfile::tempdir().unwrap();
    let item = script_in(tmp.path(), "fn main() {}\n");
    assert_eq!(
        old_crate(
            &item,
            &entry(&item, "old", Pin::Checksum("old-crate".into()))
        ),
        Some(Pin::Checksum("old-crate".into()))
    );
    // Same crate, or nothing recorded about it: nothing older to fetch.
    assert_eq!(
        old_crate(
            &item,
            &entry(&item, "old", Pin::Checksum("new-crate".into()))
        ),
        None
    );
    assert_eq!(old_crate(&item, &entry(&item, "old", Pin::None)), None);

    let mut mac = item.clone();
    mac.kind = Kind::ProcMacro;
    mac.hash = "new-sum".into();
    assert_eq!(
        old_crate(&mac, &entry(&mac, "old-sum", Pin::None)),
        Some(Pin::Checksum("old-sum".into()))
    );
    // A proc macro of the tool's own workspace is pinned by its files.
    mac.source = None;
    assert_eq!(old_crate(&mac, &entry(&mac, "old-sum", Pin::None)), None);
}

#[test]
fn diff_shows_what_changed_in_the_covered_files() {
    let tmp = tempfile::tempdir().unwrap();
    let old_base = tmp.path().join("old");
    script_in(&old_base, "fn main() {\n    old();\n}\n");
    let mut item = script_in(&tmp.path().join("new"), "fn main() {\n    new();\n}\n");
    fs::write(item.base.join("helper.rs"), "pub fn new() {}\n").unwrap();
    item.pulled.files = vec![item.base.join("helper.rs")];
    let old = OldCopy {
        version: "1.0.0".into(),
        base: old_base,
    };

    let text = diff(&item, &old).unwrap();
    assert!(text.contains("--- a/build.rs\n+++ b/build.rs\n"), "{text}");
    assert!(text.contains("-    old();\n+    new();\n"), "{text}");
    assert!(text.contains("--- /dev/null\n+++ b/helper.rs\n"), "{text}");
}

#[test]
fn records_point_at_the_previous_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let mut item = script_in(tmp.path(), "fn main() {}\n");
    item.old = Some(OldCopy {
        version: "1.0.0".into(),
        base: tmp.path().join("previous/zstd-sys-1.0.0"),
    });
    let previous = entry(&item, "old", Pin::Checksum("old-crate".into()));
    let record = review_item(
        &item,
        Some(&previous),
        None,
        "v".into(),
        Some(".project-tools/targets/t/previous/zstd-sys-1.0.0/build.rs".into()),
    );
    let p = record.previous.unwrap();
    assert_eq!(p.version.as_deref(), Some("1.0.0"));
    assert_eq!(
        p.location.as_deref(),
        Some(".project-tools/targets/t/previous/zstd-sys-1.0.0/build.rs")
    );
}

#[test]
fn nothing_is_fetched_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Project {
        root: tmp.path().to_path_buf(),
    };
    let checkout = Checkout::at(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
    );
    let mut items = vec![script_in(&tmp.path().join("p"), "fn main() {}\n")];
    fetch(&project, "t", &checkout, &mut items, true).unwrap();
    assert_eq!(items[0].old, None);
}

/// A proc macro crate at `base` with these files.
fn macro_in(base: &Path, files: &[(&str, &str)]) -> Item {
    for (path, text) in files {
        let path = base.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    Item {
        kind: Kind::ProcMacro,
        package: "derive-x".into(),
        version: "1.1.0".into(),
        path: String::new(),
        hash: "new-sum".into(),
        pin: Pin::None,
        location: base.to_path_buf(),
        base: base.to_path_buf(),
        vendored: true,
        pulled: build_files::Pulled::default(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".into()),
        old: None,
    }
}

const MANIFEST: &str = "[package]\nname = \"derive-x\"\n";

#[test]
fn a_whole_crate_diff_puts_what_it_builds_first() {
    let tmp = tempfile::tempdir().unwrap();
    let old_base = tmp.path().join("old");
    macro_in(
        &old_base,
        &[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", "mod expand;\n"),
            ("src/expand.rs", "fn old() {}\n"),
            ("tests/t.rs", "old\n"),
            ("README.md", "same\n"),
        ],
    );
    let item = macro_in(
        &tmp.path().join("new"),
        &[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", "mod expand;\nmod emit;\n"),
            ("src/expand.rs", "fn new() {}\n"),
            ("src/emit.rs", "fn emit() {}\n"),
            ("tests/t.rs", "new\n"),
            ("README.md", "same\n"),
        ],
    );
    let old = OldCopy {
        version: "1.0.0".into(),
        base: old_base,
    };

    assert_eq!(
        changes(&item, &old).unwrap(),
        Changes {
            built: vec![
                "src/emit.rs".into(),
                "src/expand.rs".into(),
                "src/lib.rs".into()
            ],
            not_built: vec!["tests/t.rs".into()],
        }
    );
    let text = diff(&item, &old).unwrap();
    assert!(text.contains("-fn old() {}\n+fn new() {}\n"), "{text}");
    assert!(text.ends_with("Not built: tests/t.rs differs\n"), "{text}");
    assert!(!text.contains("+new"), "{text}");
}

#[test]
fn a_whole_crate_that_cannot_be_followed_counts_everything_as_built() {
    let tmp = tempfile::tempdir().unwrap();
    let old_base = tmp.path().join("old");
    macro_in(
        &old_base,
        &[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", ""),
            ("tests/t.rs", "old\n"),
        ],
    );
    let item = macro_in(
        &tmp.path().join("new"),
        &[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", "include!(concat!(\"a\", env!(\"X\")));\n"),
            ("tests/t.rs", "new\n"),
        ],
    );
    let old = OldCopy {
        version: "1.0.0".into(),
        base: old_base,
    };
    let c = changes(&item, &old).unwrap();
    assert_eq!(c.built, ["src/lib.rs", "tests/t.rs"]);
    assert!(c.not_built.is_empty());
}
