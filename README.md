![trace logo](docs/images/Logo-big.png)

# trace

Trace is a static analyzer for C and C++ with a separate frontend for
JavaScript, TypeScript, and ArkTS. It writes call graphs and C/C++ value flow
to SQLite. It can reconstruct calls across native repositories and connect
managed calls to native implementations registered through ANI or NAPI.

Use it to follow C++ virtual calls and C function pointers or trace arguments
between functions. In 0.3.0, `trace inspect callgraph` can follow a call from
ArkTS into C++ and onward through the native call graph. The CLI works directly
on the saved graphs. The same C/C++ snapshots can also be queried with SQL,
the C API, or the editor language server.
[Runnable mixed-graph example](#follow-an-arkts-call-into-c)

## Quick start

Build the CLI from a checkout.

```sh
cargo build --locked --release -p trace-cli
```

Run the examples from the trace checkout. Call `target/release/trace`
directly or add its directory to your `PATH` as shown below. Prebuilt binaries are available on the
[Releases page](https://github.com/Last-Humans-Coding-Under-White-Nights/pathologist/releases).

```sh
export PATH="$PWD/target/release:$PATH"
mkdir -p ~/trace-results
trace analyze tests/fixtures/direct_call --canonical-system-headers -o ~/trace-results/direct-call.db
trace inspect ~/trace-results/direct-call.db calls --from main
```

Start with `--canonical-system-headers` for C/C++, especially on large trees.
It shares standard-header work across translation units and keeps the initial
run lightweight. Use a bare source tree or subtree and a compiler that matches
the target. Save compilation commands for small projects or focused reruns
where exact per-file build settings matter. Use `--explore` when you need to
check a specific conditional branch. Keep other configuration options off
until a question calls for them. [Canonical mode](docs/CANONICAL_SYSTEM_PRELUDE.md) · [When to increase precision](FAQ.md#when-should-i-use-compilation-commands-or-explore)

For ArkTS projects with native code, start with `--ecma-all --bundle DIR`.
It runs both frontends and enables ANI and NAPI linking. Use `--languages arkts`
for a standalone ArkTS call graph. [ECMA analysis](docs/ECMA.md#run-it)

| Goal | Workflow | Output |
| --- | --- | --- |
| Inspect native calls, value flow, or call order in a bare checkout | `trace analyze --canonical-system-headers TARGET` | One native SQLite database. Add `--sequencing` for call order. |
| Analyze an `.ets` or `.ats` file on its own | `trace analyze FILE --languages arkts -o arkts.db` | One ECMA SQLite database. |
| Inspect JS, TS, and ArkTS imports and calls across a directory | `trace analyze DIR --languages ecma -o managed.db` | One ECMA SQLite database. |
| Follow a managed call into C++ in a bare checkout | `trace analyze TARGET --canonical-system-headers --ecma-all --bundle DIR` | A catalog plus the native and ECMA databases. |
| Combine independently analyzed C/C++ projects | `trace merge app.db framework.db -o graph.db` | One reconstructed native call graph. |

See [OPTIONS.md](OPTIONS.md) for flags and defaults and the [FAQ](FAQ.md) for
build configuration, missing edges, and choosing an export mode.

## Examples

### HDF C/C++ call graph and call order

Index the HDF utility sources, then inspect buffer dispatch and the code paths
that can reach it. The example uses a checkout at `~/drivers_hdf_core`.

```sh
trace analyze ~/drivers_hdf_core/framework/utils \
  --include ~/drivers_hdf_core/framework/include/utils \
  --canonical-system-headers --sequencing --jobs 2 -o ~/trace-results/hdf-utils.db

trace inspect ~/trace-results/hdf-utils.db calls --from HdfSbufReadBuffer
trace inspect ~/trace-results/hdf-utils.db sequence --function HdfSbufReadBuffer
trace inspect ~/trace-results/hdf-utils.db diagnostics --stage preprocess
```

`HdfSbufReadBuffer` can resolve an indirect call to `SbufRawImplReadBuffer`.
The sequence view shows the call in the function's control flow. The last
command lists missing headers and other preprocessing diagnostics for the
indexed subtree. [Call sequencing guide](docs/USAGE.md#call-sequencing-control-flow-sidecar)

### Standalone ArkTS analysis

Analyze a single ArkCompiler `.ats` file and inspect calls made by its
`test_load_hashmap` function.

```sh
trace analyze ~/arkcompiler_runtime_core/static_core/plugins/ets/tests/interop_js/load_dynamic_sdk/load_sdk_class/esvalue_load_sdk_class.ats \
  --languages arkts -o ~/trace-results/arkts.db

trace inspect ~/trace-results/arkts.db calls --from test_load_hashmap
```

Select a directory when you need to resolve imports between its files.
`arkts` selects the ECMA frontend, which also discovers JavaScript and
TypeScript in directory inputs. [Standalone analysis](FAQ.md#how-do-i-analyze-an-arkts-file-on-its-own)

### ArkCompiler JS-to-ArkTS calls and runtime bridges

Index the dynamic SDK test directory from a checkout at
`~/arkcompiler_runtime_core` using both frontends. The ECMA member of the
bundle can follow `runTest` in JavaScript to `test_load_hashmap` in ArkTS.

```sh
trace analyze ~/arkcompiler_runtime_core/static_core/plugins/ets/tests/interop_js/load_dynamic_sdk/load_sdk_class \
  --ecma-all --canonical-system-headers --jobs 2 --bundle ~/trace-results/arkcompiler-sdk

trace inspect ~/trace-results/arkcompiler-sdk/trace.ecma.db calls --file load_sdk_class_test.js
```

To verify Runtime Core's native registrations, run the bridge check from the
trace checkout. It selects seven files that include the registration sources
and checks both mixed source analysis and offline linking.

```sh
python3 scripts/check_runtime_bridges.py ~/arkcompiler_runtime_core --bin target/release/trace
```

### Follow an ArkTS call into C++

The `ani_bridge` fixture shows how to capture evidence in separate analyses
and publish the cross-language links later. Point `trace inspect callgraph`
at the catalog to traverse both graphs in one query.

```sh
trace analyze tests/fixtures/ani_bridge --canonical-system-headers --emit-bridge-facts \
  -o ~/trace-results/ani-native.db
trace analyze tests/fixtures/ani_bridge --languages ecma --emit-bridge-facts \
  -o ~/trace-results/ani-ecma.db
trace merge --cxx ~/trace-results/ani-native.db --ecma ~/trace-results/ani-ecma.db \
  --bundle ~/trace-results/ani-linked
trace inspect ~/trace-results/ani-linked/trace.meta.db callgraph --file demo.ets --line 5
```

The query follows `run → nativeEcho → Echo → adjust`. Use `--direction up`
from the native implementation to find its ArkTS callers. For a single source run, use
`trace analyze tests/fixtures/ani_bridge --canonical-system-headers --ecma-all --bundle ~/trace-results/ani-source`.
[Independent snapshots](docs/ECMA.md#link-independent-snapshots) · [ANI queries](docs/ECMA.md#ani-linking-demo)

## Upgrading from 0.2.x to 0.3.0

| Area | What changes |
| --- | --- |
| CLI | Replace the standalone `trace-merge` command with `trace merge`. Native positional inputs, `-o`, and `-v` carry over. |
| C/C++ databases | The native schema is still v9. Existing graph queries keep the `raw_*` views and `merge_*_identities` tables. In `analysis_run.options_json`, the input list key changes from `merged_databases` to `input_databases`. |
| Merged edge IDs | Version 2 assigns new `call_edges.id` values. Rebuild old merge stages from their original analysis snapshots before another merge. Refresh cached edge IDs. |
| Mixed databases | A bundle contains `trace.cxx.db` (v9), `trace.ecma.db` (v2), and `trace.meta.db` (v3). Keep the three files together. The catalog identifies the snapshots in `databases` and records matched bridges and registrations in `language_bridges` and `bridge_sites`. |
| Offline mixed linking | Produce both inputs with `trace analyze --emit-bridge-facts`. Regenerate snapshots that lack the required evidence. |
| Rust | Replace the `trace-parse` dependency with `trace-cxx` and use `trace_pipeline::SnapshotLink` in place of the standalone linker API. |

[Migration steps and compatibility details](docs/PIPELINE_MIGRATION.md) ·
[0.3.0 release notes and breaking changes](CHANGELOG.md#030---2026-12-21)

## Documentation

- [Command options](OPTIONS.md) · [FAQ and troubleshooting](FAQ.md)
- [Usage and query examples](docs/USAGE.md) · [SQLite schema](docs/SQLITE_SCHEMA.md)
- [System architecture](docs/SYSTEM_ARCHITECTURE.md) · [ECMA and runtime bridges](docs/ECMA.md)
- [C API](docs/CAPI.md) · [Editor call hierarchy](docs/LSP.md)
- [Contributing](CONTRIBUTING.md) · [Code of conduct](CODE_OF_CONDUCT.md) · [MIT license](LICENSE)
