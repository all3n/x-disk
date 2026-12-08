//! Writes down what the binary is built from, so that the gateway can say it: `x-disk --version`
//! in full, and the version the console shows.
//!
//! Only what cannot be known later is written down here, as the tools said it: the binary puts
//! it into shape when it starts (`build_info` in `main.rs`), where it can be tested.

use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");

    let asked = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    };

    // Read again when the commit moves, or when anything changes that goes into the binary or
    // into what `git describe` says about the tree.
    for git_part in ["HEAD", "refs", "packed-refs"] {
        let resolved = asked(&["rev-parse", "--git-path", git_part]);
        if !resolved.is_empty() {
            let candidate = root.join(&resolved);
            if candidate.exists() {
                println!("cargo:rerun-if-changed={}", candidate.display());
            }
        }
    }
    for part in [
        "crates",
        "Cargo.toml",
        "Cargo.lock",
        ".github",
        "docs",
        "specs",
        "scripts",
        "web/src",
        "AGENTS.md",
        "Makefile",
        "README.md",
        "manager",
        "rustfmt.toml",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(part).display());
    }
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");

    // Nothing of this is there when the binary is built outside a checkout; that is fine.
    set(
        "X_DISK_BUILD_DESCRIBE",
        &asked(&["describe", "--tags", "--long", "--always", "--dirty"]),
    );
    set(
        "X_DISK_BUILD_RUSTC",
        &Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned()))
            .arg("--version")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default(),
    );
    set(
        "X_DISK_BUILD_TARGET",
        &std::env::var("TARGET").unwrap_or_default(),
    );
    // A build told to be reproducible says so with this variable, and then says the same time.
    let built = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|epoch| epoch.parse::<u64>().ok())
        .or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|passed| passed.as_secs())
        })
        .unwrap_or(0);
    set("X_DISK_BUILD_EPOCH", &built.to_string());
}

fn set(name: &str, value: &str) {
    println!("cargo:rustc-env={name}={value}");
}
