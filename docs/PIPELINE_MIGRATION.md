# Upgrade to 0.3.0 and pipeline rollout

The deployed CLI uses `trace analyze` for source analysis and `trace merge` for
saved snapshots. The same pipeline owns native cross-repository linking and
ANI/NAPI linking. This page covers upgrades from 0.2.x and the remaining
steps toward lightweight Semantic IR.
[System architecture](SYSTEM_ARCHITECTURE.md)

## Breaking changes in 0.3.0

### CLI and scripts

| Previous workflow | Current workflow |
| --- | --- |
| Build or install the `trace-merge` package and binary | Build or install `trace-cli`. Its `trace` binary includes `merge`. The standalone package and executable have been removed. |
| `trace-merge a.db b.db [-o graph.db] [-v]` | `trace merge a.db b.db [-o graph.db] [-v]`. The default remains `unified.db`. |
| `trace-merge --version` | `trace --version`. Use `trace merge --help` for linker options. |
| Parse native progress or completion lines on stderr | The progress prefix becomes `trace merge:`. The `merge diagnostics` and `merge complete:` markers retain their spelling. |
| Run `scripts/bench_merge.py` with standalone linker binaries | Pass two `trace` binaries that implement `merge` to the same script. |
| Override the linker coverage floor | Pass `--floor trace-pipeline::native_link=PERCENT` to `scripts/coverage_check.py`. |

Mixed snapshot linking is a new mode. It requires `--cxx`, `--ecma` and
`--bundle` together and runs both ANI and NAPI. Its named inputs are
mutually exclusive with positional inputs and `-o`. To select individual
passes, use `--link-ani` or `--link-napi` in a mixed `trace analyze` run.
The source analysis flags retain their names. If you parse source-analysis
stderr, the ANI and NAPI summaries now include counts for registration calls,
resolved entries and matched endpoints. See [bridge coverage](ECMA.md#bridge-coverage).

### SQLite compatibility

Both versions use C/C++ schema v9, the `merge` run and diagnostic stage, and
the `merge_target_identities`, `merge_function_identities` and
`merge_call_site_identities` tables. SQL queries keep the same relation and
column names, including the `raw_` identity views. Read the run metadata
to distinguish a source snapshot from a merged graph and to determine
the identity version.

```sql
SELECT schema_version,
       json_extract(options_json, '$.stage') AS stage,
       json_extract(options_json, '$.call_edge_identity_version') AS edge_identity_version,
       json_extract(options_json, '$.input_databases') AS input_databases
FROM analysis_run;

SELECT * FROM diagnostics WHERE stage = 'merge';
```

The new hash domains change version-2 identities and numeric `call_edges.id`
values. Treat cached IDs, references and baselines keyed by those IDs as stale.
The input list in `analysis_run.options_json` is now `input_databases`.
Update queries that extract `$.merged_databases` to use `$.input_databases`.

Existing linked graphs remain readable for supported graph queries. Staged
linking accepts only graphs with `stage = "merge"`,
`call_edge_identity_version = 2` and complete identity tables. Rebuild every
version-1 stage from the original analysis snapshots. A graph generated
by the preview `trace link` command remains readable and also needs a
rebuild for staged merges. Rebuilding a preview version-2 graph from the
same snapshots preserves IDs for unchanged edges.

The native merge still accepts C/C++ analysis snapshots in v7–v9 when
the required call-graph columns are present. The separate
`linking_facts.version` format keeps support for versions 1–3.
[Native SQLite contract](SQLITE_SCHEMA.md#native-linker-inputs-and-output)

## New SQLite outputs

Version 0.2.x exported native databases. Version 0.3.0 adds standalone ECMA
snapshots and mixed bundles. Each graph has its own database and local IDs.

| File or output | Tables introduced in 0.3.0 |
| --- | --- |
| Standalone ECMA snapshot or `trace.ecma.db` (v2) | `modules`, `imports`, `exports`, `classes`, `interfaces`, `enums`, and `type_aliases`, alongside ECMA-specific `files`, `functions`, `call_sites`, `call_edges`, and run metadata. |
| `trace.meta.db` (v3) | `databases` identifies the member snapshots, `symbol_owners` maps exported symbols and endpoint keys to them, `language_bridges` records the links, `bridge_sites` records native registrations, and `bridge_diagnostics` records observations from the passes. |
| Standalone C/C++ or ECMA snapshot with `--emit-bridge-facts` | `bridge_facts` stores versioned linking evidence. The C/C++ snapshot also carries `bridge_native_endpoints` with keys for its native endpoints. |

Attach the member graphs for cross-language queries. Join catalog endpoint
IDs against the database indicated by each endpoint's database ID. Keep the
catalog and member files together. For offline mixed linking, regenerate
original language snapshots that lack the required evidence. A native merge
output does not contain the registrations required for mixed linking.
[Schema and example queries](ECMA.md#sqlite-snapshots) · [Bridge evidence schema](SQLITE_SCHEMA.md#runtime-bridge-evidence)

### Refresh ECMA graph baselines

When upgrading an ECMA preview, discovery now includes `.ats` and `.d.ats`,
and extensionless lookup can select `.ats` ahead of `.ts` or `.js`. This can
change module selection, database-local IDs and counts for the same checkout.
Updated ANI and NAPI matching can also move or resolve bridge endpoints. Refresh
expected graphs using module keys, symbol keys and source positions. Keep both language
snapshots with the catalog and use the catalog's database identities to
scope endpoint IDs. [ECMA discovery and resolution](ECMA.md#parsing-and-discovery)

## Move existing workflows

1. Build and deploy `trace` from the `trace-cli` package. Update CI jobs,
   scripts, editor tasks, and packaging to invoke its `merge` subcommand.
   Use the existing C/C++ databases as positional arguments. `-o` selects
   the output and defaults to `unified.db`. `-v` enables detailed diagnostics.

   ```sh
   cargo build --locked --release -p trace-cli
   target/release/trace merge app.db proxy.db stub.db -o unified.db
   target/release/trace inspect unified.db calls
   ```

2. Reuse native snapshots in schema versions 7, 8, or 9 when they supply
   the required call-graph columns. For staged runs, use native outputs with
   `call_edge_identity_version = 2`. Rebuild older linked graphs from the
   original analysis databases, starting with the leaves of the build.
   Refresh cached edge IDs and downstream references after switching.
   A previous graph remains queryable and can be used for rollback.
   If only that graph survives, recover the original analysis snapshots
   or regenerate them before linking again. An input missing optional linking
   facts provides the available graph and produces an incomplete-recovery
   diagnostic. Re-analyze only when a required schema capability or newer
   evidence is needed. Preserve the original snapshots for source-level
   value and provenance queries.
   [Native input and output contract](SQLITE_SCHEMA.md#native-linker-inputs-and-output)

3. For mixed artifact linking, produce one native and one ECMA analysis
   snapshot with `--emit-bridge-facts`. Start the native analysis in canonical
   mode on a bare source tree. For Node-style NAPI, start with the header model
   and available GN ownership evidence. Supply build metadata for a focused
   rerun when the result depends on an exact configuration or link image.
   ANI also needs the registration source at indexing time.
   The canonical system-header prelude reuses preprocessing work. The target's
   include paths and link-image metadata still come from the build configuration.
   For an existing snapshot without bridge evidence, regenerate that
   snapshot from its sources. [Diagnose a missing NAPI edge](ECMA.md#missing-node-headers)

   ```sh
   trace analyze ./native --canonical-system-headers --emit-bridge-facts -o native.db
   trace analyze ./managed --languages ecma --emit-bridge-facts -o managed.db
   trace merge --cxx native.db --ecma managed.db --bundle linked
   ```

   Store the catalog and both member files together. In a single source
   checkout, `trace analyze . --canonical-system-headers --ecma-all --bundle linked`
   builds the same kind of catalog using endpoint evidence from the running analysis.
   [Mixed snapshot workflow](ECMA.md#link-independent-snapshots)

4. Roll out against fixed inputs. Compare call endpoints, resolutions,
   source positions and multiplicity across versions. Compare edge IDs only
   within the same identity version.
   For mixed outputs, compare each bridge and registration site and verify
   catalog digests against both member files. Exercise duplicate, reordered,
   and overlapping native inputs, plus native and mixed failure cases.
   Publish into a fresh output path or directory first. To roll back, point
   consumers at the prior verified output and keep the input snapshots.

   ```sh
   cargo test --locked --workspace
   cargo test --locked -p trace-cli --test it link_
   cargo test --locked -p trace-cli --test it ecma_cases
   ```

   `scripts/bench_merge.py` invokes `merge` on both supplied CLI binaries.
   Use builds with the same identity format. Compare logical rows on identical inputs before interpreting
   performance. Run timed release builds serially and record wall time,
   peak RSS, input configuration, output size, and completeness.
   [Measurement history](EVAL_REPORT.md)

## Rust integration

- Replace the `trace-parse` package and `trace_parse` imports with `trace-cxx`
  and `trace_cxx`. It remains the native frontend. `trace-pipeline` provides
  the common source and snapshot orchestration APIs.
- For saved databases, replace `trace_merge::merge_databases` and
  `MergeOptions` with a plan in `trace_pipeline`. Construct `SnapshotLink::Native { inputs, output }`
  or `SnapshotLink::Mixed { cxx, ecma, output, version }`. Call `run()` and
  match `SnapshotLinkReport`. The caller renders diagnostics and supplies the mixed
  catalog version. Native outputs retain the package version in their digest.
  The former `MergeReport`, `MergeWarning` and `WarningKind` types become
  `NativeLinkReport`, `NativeLinkWarning` and `LinkWarningKind`.

### Preview pipeline APIs

- `ProgramBundle` now exposes `cxx: Option<PrimaryIndex>` and
  `ecma: Option<EcmaOutput>`. Replace `primary()`, `satellite()`,
  `satellite_mut()`, `program()`, `iter()`, `len()` and `is_empty()` with
  access to these fields. The `SatelliteOutput` and `SatelliteFacts` types
  have been removed. Use `index.program` for the native `Program`.
- `PipelineResult.analyses` and `AnalysisRecord` were replaced by
  `cxx: Option<CxxAnalysis>` and `ecma: Option<AnalysisResult>`. The native
  result owns its PAG and solved graph. ECMA callers that used its internal
  PAG must consume the solved graph or implement a consumer inside the
  ECMA adapter. `build_programs` returns the typed bundle for indexing alone.
- For staged analysis, replace `build_primary` and `analyze_primary` with
  `index_primary` followed by `solve_cxx(&index)`. Replace `run_ecma` with
  `solve_ecma`, which returns `EcmaAnalysis { output, result }`.
  Pass `&PrimaryIndex` and `&EcmaOutput` to `link_bridges` so the ECMA
  symbol table stays paired with its facts. Index the native program with
  each requested pass or enable `collect_bridge_facts` before indexing.
  To export native bridge evidence, pass `NativeBridgeEvidence` to
  `export_to_sqlite_with_bridge_facts` with the serialized payload and IDs
  from `NativeBridgeFacts::endpoint_ids()`.
- `trace-db` owns the [native identity schema](SQLITE_SCHEMA.md#merged-identity-metadata).
  Native link results record `stage = "merge"` and `input_databases`.
  Use `trace_db::is_native_link_run` to recognize native graphs from either
  generation and read the identity version before reusing stored edge IDs.
- Update complete struct literals for `PipelineConfig.collect_bridge_facts`,
  `EcmaOptions.jobs`, `PreprocessOptions.missing_header_macros`, and the
  `coverage` fields in `AniLinks` and `NapiLinks`. When constructing a
  `trace_ir::LinkTarget` without GN evidence, set `shared_library_hint`
  and `shared_library_owner` to `None`, and set `output_is_synthetic` to
  `false` when the path comes from link metadata. These fields describe
  source-time evidence. SQLite `link_targets` keeps its existing columns.

## Semantic IR rollout

### Implemented boundary

`Pipeline::run` and the staged CLI share language-local indexing and solver
adapters. C/C++ owns its PAG, models and IPC analysis. ECMA currently reuses
`Program` and the shared solver behind its adapter. `link_facts` works on
projected runtime evidence. `SnapshotLink` dispatches native graph reconstruction
and mixed catalog publication. [Execution and ownership](SYSTEM_ARCHITECTURE.md#execution-and-ownership)

The two snapshot modes have different input contracts. A linked native graph
carries dispatch and IPC provenance. A mixed catalog requires the original
native and ECMA snapshots with bridge facts. Passing a flattened graph as
the native member would lose ownership of runtime registrations.

### Stage one acceptance

The first stage establishes explicit language-owned results and exercises
them with the existing graph and bridge consumers. The runtime adapters
keep their temporary source indexes private. Only compact declarations,
registrations, IDs, original positions, counts and diagnostics cross the
snapshot boundary. The first stage uses the existing ECMA program and
solver. No second language-wide call graph is required.

```sh
cargo build --locked -p trace-cli
python3 scripts/check_runtime_bridges.py ~/arkcompiler_runtime_core
```

This check selects seven files, runs direct analysis, exports both
snapshots, moves the source tree and links offline. It compares endpoint
names and descriptor coordinates, then checks a JS invocation of the
function returned by the ETS runtime. Use the [measured baseline](EVAL_REPORT.md#lightweight-runtime-core-check)
for the tested revision and [coverage definitions](ECMA.md#bridge-coverage)
to interpret counts. The source subset is the default validation path.
Standard-library indexing, SDK installation and a project-wide compilation
database are outside the scope of this stage.

### Native registration recovery

The missing-header model and GN library hints are independent. Their
diagnostics survive offline linking. Regenerate the native snapshot for
new registration rules or changed build inputs. Regenerate the ECMA
snapshot for loader or ETS model changes. Reuse an unchanged member for
a one-sided update. [Fallback policy](ECMA.md#missing-node-headers)

Further work should follow a confirmed miss on a bounded fixture. Remaining
cases include mutable global handles, tables passed through arbitrary
helpers, loader values stored in object fields, dynamic descriptors and
ambiguous overloads. Preserve the unresolved case until a rule can identify
the owner and explain competing evidence. Compare peak memory and timing
against the same source subset on the base revision before expanding a model.

### Subsequent architecture work

| Milestone | Implementation | Acceptance |
| --- | --- | --- |
| Multiple native inputs in a mixed view | Keep registration ownership keyed by source snapshot, original endpoint and image. Compare catalog references with explicit remapping into a linked native graph. | A managed call reaches its provider across repositories. Reordered and overlapping inputs preserve identities, ambiguity and source positions. |
| Independent ECMA representation | Select a concrete unresolved language case. Replace the implementation behind the ECMA adapter and adapt its exporter while preserving the projected evidence contract. | Compare declaration identity, direct and indirect calls per site, callable arguments and returns, budget behavior, diagnostics, time and memory. |
| First cross-language value query | Specify the ABI slots, runtime context, conversions and provenance for one ANI, NAPI or IPC operation. | A source-backed fixture proves the supported transfer and identifies missing ABI evidence. Measure the extra cost separately from graph linking. |

For every new fact, document its producing stage, consumer, identity,
lifetime and expected cardinality. Keep graph-only workflows independently
testable. [Extension rules](LANGUAGE_EXTENSIONS.md) · [Schema contract](SQLITE_SCHEMA.md)
