# Releasing trace

All workspace crates share the version in `[workspace.package]` in the root
`Cargo.toml`. A release tag must be exactly that version prefixed by `v`; for
example, workspace version `0.3.0` uses `v0.3.0`. The validator also
requires the `vMAJOR.MINOR.PATCH` shape and rejects any other tag before
reading the manifest.

## Release checklist

1. Update `[workspace.package].version` in `Cargo.toml`, refresh the workspace
   entries in `Cargo.lock`, and update the Doxygen project versions.
2. Write a `## X.Y.Z - YYYY-MM-DD` section in `CHANGELOG.md`. Give breaking
   changes a separate heading and link to the upgrade guide from the README.
3. Verify the release tree:

   ```bash
   cargo fmt --all -- --check
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo test --locked --workspace
   sh scripts/check_release_tag.sh vX.Y.Z
   ```

4. Commit the version and changelog changes.
5. Create the matching annotated tag: `git tag -a vX.Y.Z -m "trace vX.Y.Z"`.
6. Push the release commit, then push the tag: `git push origin master` followed
   by `git push origin vX.Y.Z`.

CI rejects a tag that differs from the workspace version. A valid tag builds
the same Linux x64, Linux arm64, and Windows x64 archives as `master-latest`.
Once that CI run succeeds, `.github/workflows/release.yml` publishes a normal
GitHub release for the tag, attaching the CI-built archives with generated
notes. It publishes only when the run's head branch names a tag that still
points at the built commit, so branch pushes (including branches named `v*`)
never publish. Pushes to `master` continue to replace the rolling
`master-latest` prerelease.

## Build provenance

`trace --version` reports `VERSION (COMMIT DATE)`, with `-dirty` appended to the
commit when the build came from a modified checkout. CI sets
`TRACE_BUILD_GIT_SHA`, `TRACE_BUILD_GIT_DIRTY`, and `TRACE_BUILD_DATE`
explicitly, so released binaries always carry accurate provenance.

For local builds the flag is advisory. Cargo re-runs the build script only when
`.git/HEAD`, `.git/index`, or a file under `crates/trace-cli/` changes, so
editing another crate can leave a previously clean `-dirty` state in place. Set
the environment overrides, or touch a `crates/trace-cli/` file, when a local
build's reported provenance has to be exact.

Publishing the workspace crates to crates.io is not part of this process.
