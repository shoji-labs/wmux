//! wmuxcore.dll's version resource.
//!
//! Its own, naming wmuxcore.dll: a file with no version metadata, or another
//! file's, looks suspect to a heuristic scanner. The version is wmux's, read
//! from the wmux crate's Cargo.toml, so every file of a release carries the
//! same one. A library takes the manifest of the program that loads it, so
//! it has none.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../Cargo.toml");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = wmux_version();
    let mut resource = winresource::WindowsResource::new();
    resource.set("ProductName", "wmux");
    resource.set("FileDescription", "wmux commands, run in process");
    resource.set("CompanyName", "Shoji Labs");
    resource.set(
        "LegalCopyright",
        "Copyright (c) 2026 Shoji Labs. MIT licensed.",
    );
    resource.set("OriginalFilename", "wmuxcore.dll");
    resource.set("InternalName", "wmuxcore");
    resource.set("Comments", "https://github.com/shoji-labs/wmux");
    resource.set("FileVersion", &version);
    resource.set("ProductVersion", &version);
    let packed = packed_version(&version);
    resource.set_version_info(winresource::VersionInfo::FILEVERSION, packed);
    resource.set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed);
    if let Err(error) = resource.compile() {
        println!("cargo:warning=could not embed the version resource: {error}");
        println!("cargo:warning=wmuxcore will build, but without version metadata");
    }
}

/// The `version` of the wmux package, ../Cargo.toml's first `version = "..."`.
fn wmux_version() -> String {
    let manifest = std::fs::read_to_string("../Cargo.toml").expect("the wmux crate's Cargo.toml");
    manifest
        .lines()
        .find_map(|line| {
            let value = line
                .trim()
                .strip_prefix("version")?
                .trim_start()
                .strip_prefix('=')?;
            Some(value.trim().trim_matches('"').to_owned())
        })
        .expect("a version in the wmux crate's Cargo.toml")
}

/// `1.2.3` as a resource's packed version: 16 bits each for major, minor, patch and build.
fn packed_version(version: &str) -> u64 {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0) & 0xFFFF;
    (next() << 48) | (next() << 32) | (next() << 16)
}
