#![allow(missing_docs)]

use std::{env, error::Error};
use vergen::{Build, Cargo, Emitter};
use vergen_git2::Git2;

fn main() -> Result<(), Box<dyn Error>> {
    let mut emitter = Emitter::default();

    let build_builder = Build::builder().build_timestamp(true).build();
    emitter.add_instructions(&build_builder)?;

    let cargo_builder = Cargo::builder().features(true).target_triple(true).build();
    emitter.add_instructions(&cargo_builder)?;

    let git_builder = Git2::builder()
        .describe(false, true, None)
        .dirty(true)
        .sha(false)
        .build();
    emitter.add_instructions(&git_builder)?;

    emitter.emit_and_set()?;

    let sha = env::var("VERGEN_GIT_SHA")?;
    let sha_short = &sha[0..7];

    // MakefileBuild.mk pins the suffix. Derived from git it would depend on how
    // the release system checked the code out: its shallow clones see no tags,
    // and the helper script it drops into the checkout counts as dirty.
    println!("cargo:rerun-if-env-changed=MORPH_VERSION_SUFFIX");
    let version_suffix = match env::var("MORPH_VERSION_SUFFIX") {
        Ok(suffix) => suffix,
        Err(_) => {
            let is_dirty = env::var("VERGEN_GIT_DIRTY")? == "true";
            // if not on a tag: v0.2.1-4-gabcdef1
            // if on a tag:     v0.2.1
            let not_on_tag = env::var("VERGEN_GIT_DESCRIBE")?.ends_with(&format!("-g{sha_short}"));
            if is_dirty || not_on_tag {
                "-dev".to_string()
            } else {
                String::new()
            }
        }
    };

    println!("cargo:rustc-env=MORPH_VERSION_SUFFIX={version_suffix}");
    println!("cargo:rustc-env=VERGEN_GIT_SHA_SHORT={}", &sha[..8]);

    let out_dir = env::var("OUT_DIR").unwrap();
    let profile = out_dir.rsplit(std::path::MAIN_SEPARATOR).nth(3).unwrap();
    println!("cargo:rustc-env=MORPH_BUILD_PROFILE={profile}");

    let pkg_version = env!("CARGO_PKG_VERSION");

    // Short: "0.2.1 (c957148)"
    println!("cargo:rustc-env=MORPH_SHORT_VERSION={pkg_version}{version_suffix} ({sha_short})");

    // Long version lines (matches reth's RETH_LONG_VERSION_* naming so we can reuse
    // RethCliVersionConsts without patching upstream)
    println!("cargo:rustc-env=MORPH_LONG_VERSION_0=Version: {pkg_version}{version_suffix}");
    println!("cargo:rustc-env=MORPH_LONG_VERSION_1=Commit SHA: {sha}");
    println!(
        "cargo:rustc-env=MORPH_LONG_VERSION_2=Build Timestamp: {}",
        env::var("VERGEN_BUILD_TIMESTAMP")?
    );
    println!(
        "cargo:rustc-env=MORPH_LONG_VERSION_3=Build Features: {}",
        env::var("VERGEN_CARGO_FEATURES")?
    );
    println!("cargo:rustc-env=MORPH_LONG_VERSION_4=Build Profile: {profile}");

    // P2P client version: morph-reth/v0.2.1-c957148/x86_64-unknown-linux-gnu
    println!(
        "cargo:rustc-env=MORPH_P2P_CLIENT_VERSION=morph-reth/v{pkg_version}-{sha_short}/{}",
        env::var("VERGEN_CARGO_TARGET_TRIPLE")?
    );

    Ok(())
}
