// Reuse trace-cli's build-identity logic so databases produced through
// `trace_index` carry the same provenance the CLI stamps (`0.3.1 (sha date)`):
// see crates/trace-cli/build.rs.
#[path = "../trace-cli/build_support.rs"]
mod build_support;

use build_support::{current_utc_date, git_output, parse_dirty, BuildMetadata};
use std::env;
use std::path::Path;

fn main() {
    for name in [
        "TRACE_BUILD_GIT_SHA",
        "TRACE_BUILD_GIT_DIRTY",
        "TRACE_BUILD_DATE",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../trace-cli/build_support.rs");

    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if let Some(git_dir) = build_support::git_dir(&workspace_root) {
        println!("cargo:rerun-if-changed={}", git_dir.join("HEAD").display());
        println!("cargo:rerun-if-changed={}", git_dir.join("index").display());
    }

    let metadata = BuildMetadata {
        commit: env::var("TRACE_BUILD_GIT_SHA")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| git_output(&["rev-parse", "--short=7", "HEAD"]))
            .unwrap_or_else(|| "unknown".to_owned()),
        dirty: env::var("TRACE_BUILD_GIT_DIRTY")
            .ok()
            .map(|value| parse_dirty(&value))
            .unwrap_or_else(|| {
                git_output(&["status", "--porcelain"]).is_some_and(|output| !output.is_empty())
            }),
        date: env::var("TRACE_BUILD_DATE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(current_utc_date),
    };
    println!(
        "cargo:rustc-env=TRACE_BUILD_VERSION={}",
        build_support::format_version(env!("CARGO_PKG_VERSION"), &metadata)
    );
}
