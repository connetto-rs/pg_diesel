//! Records the git revision the crate is built from in `PG_DIESEL_REVISION`,
//! left unset when the sources carry no git metadata.

use std::{path::Path, process::Command};

/// Runs `git` with `arguments` in the crate's directory and returns its
/// trimmed output, `None` when git is missing or fails.
fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(text.trim().to_owned())
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // A commit moves the branch `HEAD` names, so the script reruns when
    // `HEAD`, the loose branch refs or the packed refs change.
    for watched in ["HEAD", "refs/heads", "packed-refs"] {
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", watched])
            && Path::new(&path).exists()
        {
            println!("cargo::rerun-if-changed={path}");
        }
    }
    if let Some(revision) = git(&["rev-parse", "HEAD"]) {
        println!("cargo::rustc-env=PG_DIESEL_REVISION={revision}");
    }
}
