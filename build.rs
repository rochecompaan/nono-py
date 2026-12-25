//! Builds the macOS supervisor into OUT_DIR. Maturin copies it into the package
//! because it does not ship a `bin` target next to an extension module.

use std::{env, fs, path::PathBuf, process::Command};

const NAME: &str = "nono-py-supervisor";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=crates/nono-py-exec");
    if var("CARGO_CFG_TARGET_OS") != "macos" {
        return;
    }

    let out = PathBuf::from(var("OUT_DIR"));
    let target = var("TARGET");
    // A separate target directory avoids a deadlock on the outer build lock.
    let target_dir = out.join("supervisor-target");
    let release = var("PROFILE") == "release";

    let mut cargo = Command::new(var("CARGO"));
    cargo
        .args([
            "build",
            "--locked",
            "--manifest-path",
            "crates/nono-py-exec/Cargo.toml",
        ])
        .args(["--bin", NAME, "--target", &target, "--target-dir"])
        .arg(&target_dir);
    if release {
        cargo.arg("--release");
    }
    let status = cargo.status().expect("cargo must start");
    assert!(status.success(), "building {NAME} failed");

    let profile = if release { "release" } else { "debug" };
    fs::copy(
        target_dir.join(&target).join(profile).join(NAME),
        out.join(NAME),
    )
    .expect("the supervisor must be copied to OUT_DIR");
}

fn var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} must be set by cargo"))
}
