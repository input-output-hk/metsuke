//! ADR 0006 wants the agent's version embedded at server build, and this
//! server does not depend on the agent crate (`metsuke-wire` says why), so
//! the version comes out of the manifest.

use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"))
        .join("../metsuke/Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", manifest.display()));
    let parsed: toml::Table = text
        .parse()
        .unwrap_or_else(|error| panic!("cannot parse {}: {error}", manifest.display()));
    let version = parsed
        .get("package")
        .and_then(|package| package.get("version"))
        .and_then(|version| version.as_str())
        .unwrap_or_else(|| panic!("{} has no package.version", manifest.display()));
    println!("cargo::rerun-if-changed={}", manifest.display());
    println!("cargo::rustc-env=CLIENT_VERSION={version}");

    let server: toml::Table = include_str!("Cargo.toml").parse().expect("server manifest");
    let minimum = server["package"]["metadata"]["metsuke"]["minimum-agent-version"]
        .as_str()
        .expect("the server must declare a minimum agent version");
    let floor = semver::Version::parse(minimum).expect("valid minimum-agent-version");
    let latest = semver::Version::parse(version).expect("valid client package.version");
    assert!(
        latest.cmp_precedence(&floor).is_ge(),
        "the advertised agent must be supported"
    );
    println!("cargo::rerun-if-changed=Cargo.toml");
    println!("cargo::rustc-env=MINIMUM_AGENT_VERSION={minimum}");
}
