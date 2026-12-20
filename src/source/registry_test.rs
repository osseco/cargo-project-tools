use super::*;

fn entry(v: &str, yanked: bool) -> IndexEntry {
    IndexEntry {
        name: "x".into(),
        vers: v.parse().unwrap(),
        cksum: String::new(),
        yanked,
    }
}

#[test]
fn index_paths() {
    assert_eq!(index_path("a"), "1/a");
    assert_eq!(index_path("ab"), "2/ab");
    assert_eq!(index_path("abc"), "3/a/abc");
    assert_eq!(index_path("Serde"), "se/rd/serde");
    // A byte slice would panic inside a multi-byte character.
    assert_eq!(index_path("é"), "1/é");
    assert_eq!(index_path("aé€"), "3/a/aé€");
    assert_eq!(index_path(""), "");
}

#[test]
fn selects_latest_stable_non_yanked() {
    let e = [
        entry("1.0.0", false),
        entry("1.2.0", true),
        entry("1.1.0", false),
        entry("2.0.0-rc.1", false),
    ];
    assert_eq!(select(&e, None).unwrap().vers.to_string(), "1.1.0");
    let req = parse_req("1.0.0").unwrap();
    assert_eq!(select(&e, Some(&req)).unwrap().vers.to_string(), "1.0.0");
    let req = parse_req("=2.0.0-rc.1").unwrap();
    assert_eq!(
        select(&e, Some(&req)).unwrap().vers.to_string(),
        "2.0.0-rc.1"
    );
}

#[test]
fn lowest_patched_version() {
    let e = [
        entry("1.0.0", false),
        entry("1.0.1", true),
        entry("1.0.2", false),
        entry("1.1.0", false),
    ];
    let cur = Version::parse("1.0.0").unwrap();
    let a = vec![VersionReq::parse(">=1.0.1").unwrap()];
    assert_eq!(
        lowest_patched(&e, &cur, std::slice::from_ref(&a))
            .unwrap()
            .vers
            .to_string(),
        "1.0.2"
    );
    // A second advisory needing >=1.1.0 moves the fix up.
    let b = vec![VersionReq::parse(">=1.1.0").unwrap()];
    assert_eq!(
        lowest_patched(&e, &cur, &[a, b]).unwrap().vers.to_string(),
        "1.1.0"
    );
}

#[test]
fn rejects_unsafe_archive_paths() {
    assert!(inner_path(Path::new("x-1.0.0/../evil"), "x-1.0.0").is_err());
    assert!(inner_path(Path::new("other/file"), "x-1.0.0").is_err());
    assert!(inner_path(Path::new("x-1.0.0/.git/config"), "x-1.0.0").is_err());
    assert!(inner_path(Path::new("x-1.0.0/sub/.GIT"), "x-1.0.0").is_err());
    assert_eq!(
        inner_path(Path::new("x-1.0.0/src/lib.rs"), "x-1.0.0").unwrap(),
        Some(PathBuf::from("src/lib.rs"))
    );
}

#[test]
fn rejects_bad_names() {
    assert!(validate_name("../etc").is_err());
    assert!(validate_name("cargo-nextest").is_ok());
}

#[test]
fn a_package_name_becomes_one_path_component() {
    assert_eq!(safe_component("serde_json"), "serde_json");
    assert_eq!(safe_component("cargo-nextest"), "cargo-nextest");
    assert_eq!(safe_component("../../etc"), ".._.._etc");
    assert_eq!(safe_component("a/b\\c"), "a_b_c");
    assert!(!safe_component("/abs").starts_with('/'));
}
