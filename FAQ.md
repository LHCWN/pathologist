# FAQ

[Runnable examples](README.md#examples) · [Command options](OPTIONS.md) · [Migration from 0.2.x](docs/PIPELINE_MIGRATION.md)

## Choosing a workflow

### Which analysis mode should I start with?

For an initial C/C++ pass, choose `--canonical-system-headers` with a compiler
that matches the target. The shared standard-header prelude makes this a
lightweight starting point for large trees. For ArkTS with native code,
combine canonical mode with `--ecma-all --bundle DIR` to include both languages
and resolve ANI/NAPI links. Use `--languages arkts` for a standalone ArkTS graph.
[Canonical mode](docs/CANONICAL_SYSTEM_PRELUDE.md) · [ArkCompiler example](README.md#arkcompiler-js-to-arkts-calls-and-runtime-bridges)

### How do I analyze an ArkTS file on its own?

Run `trace analyze ./main.ets --languages arkts -o arkts.db`, or pass an `.ats`
file. Open the result with `trace inspect arkts.db calls`. This mode runs the
ECMA frontend and writes a single database. To resolve local imports, pass
the containing source directory. Directory discovery covers every supported
ECMA dialect. [ArkCompiler example](README.md#standalone-arkts-analysis)

### When should I use compilation commands or explore?

Use `--compile-commands` for small projects or focused reruns that need the
exact flags, includes, and macros of the build. Use `--explore` with a bounded
budget when the answer depends on code excluded by a preprocessor condition.
The GN define report can help identify which definitions to test. Add SDK roots,
function models, or extra export detail when a specific query needs them.

The canonical prelude requires bare-tree indexing. Trace can automatically
select configured indexing from local build metadata. Check stderr for
`canonical-prelude` or a warning that the flag was ignored. To get a canonical
first pass, choose a source checkout or subtree without the configuration that
triggers configured indexing.
[Compilation databases](docs/USAGE.md#compilation-databases-62) · [Explore limits](docs/USAGE.md#limits-of---explore) · [GN define evidence](docs/GN_DEFINES.md)

### When should I analyze sources or merge saved databases?

Start with `trace analyze` for each source tree. Use `trace merge` with native
snapshots to reconstruct one C/C++ call graph across repositories. Keep the
original native databases for value-flow queries. For C/C++ and ECMA in one
checkout, `trace analyze --ecma-all --bundle DIR` builds both graphs and
matches native registrations. For separate checkouts, add `--emit-bridge-facts`
to each analysis and pass the resulting snapshots to the mixed merge command.
[Native linking](OPTIONS.md#trace-merge) · [Independent mixed snapshots](docs/ECMA.md#link-independent-snapshots)

### Which database do I open after a mixed run?

Open `trace.cxx.db` for native queries and `trace.ecma.db` to list managed
calls. Pass `trace.meta.db` to `trace inspect callgraph` to follow calls across
ANI/NAPI bridges. Open the catalog in SQLite to query individual endpoints
and registrations. The catalog uses database IDs to scope function IDs.
Keep the catalog and both graphs together when copying the bundle.
[SQLite queries for the mixed catalog](docs/ECMA.md#ani-linking-demo)

### Can I reuse databases from 0.2.x?

The native schema is still v9. Existing native analysis snapshots can feed
`trace merge`. You can still inspect a version-1 merged graph. To use it as
input to another merge, rebuild it from the original analysis snapshots and
refresh any cached edge IDs. Independent mixed linking needs snapshots
produced with `--emit-bridge-facts`.
[Migration checklist](docs/PIPELINE_MIGRATION.md#move-existing-workflows)

## Troubleshooting

### Where do I start when a native call is missing?

Run `trace inspect DB diagnostics` and check for unresolved includes and
partial solver runs. Use `--include` for a specific missing include path and
`--dep` for headers that should contribute declarations. If the result depends
on a particular build setting, rerun the relevant scope with that setting.
An unresolved indirect call can still be present in `call_sites` when no target
was found.
[Compilation databases](docs/USAGE.md#compilation-databases-62) · [Unresolved calls in SQL](docs/SQLITE_SCHEMA.md#unresolved-indirect-call-sites)

### Why is an ANI or NAPI link missing?

Check bridge coverage and `bridge_diagnostics` in the catalog. ANI needs a
managed native declaration and a supported native registration. NAPI needs a
recognized loader and member, a known module owner, and a supported native
export. For a missing `node_api.h`, the analyzer can model `NAPI_MODULE` in
C++ when the output or GN ownership identifies the library. For a quick check,
run the [README Runtime Core example](README.md#arkcompiler-js-to-arkts-calls-and-runtime-bridges).
[Coverage and diagnostic steps](docs/ECMA.md#bridge-coverage)

### Why can I list calls but get no dataflow or call sequences?

Native merge outputs provide the reconstructed call graph. Run dataflow and
slice queries on an original C/C++ analysis snapshot. The default native
export supports value-flow queries. Use `--full-export` for all variable and
type rows, or `--debug-points-to` to retain points-to sets. Call sequences
require `--sequencing` at analysis time. A merged graph can have partial
sequence coverage if only some inputs recorded it.
[Export modes](OPTIONS.md#cc-export-modes) · [Inspect sequence](OPTIONS.md#trace-inspect-sequence)

### How do I analyze calls into an unavailable framework?

Add the framework headers with `--include` and `--dep` to supply declarations.
If the implementation is available, index it and merge the snapshots. When
only its behavior is known, a targeted `--models` file can represent an
accessor, a callback, or an IPC boundary.
[Source-backed linking](OPTIONS.md#cross-project-analysis-with-framework-sources) · [Fallback models](OPTIONS.md#missing-framework-fallbacks)

## Known imprecision

- All paths merged; no null-check refinement.
- Call order (`--sequencing`) is control-flow reachability, not path feasibility; see [Call sequencing](docs/USAGE.md#call-sequencing-control-flow-sidecar), "Limits".
- `free` does not invalidate pointers.
- `FieldSummary` may connect unrelated struct instances. [Isolated local
  callback fields](docs/POINTERS.md#isolated-local-callback-fields) use the cells of
  their own objects. After a move
  from one object to another, both the old and new writes to a callback
  field may reach a call on the destination object.
- **Moved-from values.** The may-analysis preserves the source's
  possible pointees after `std::move`. A moved-from `std::unique_ptr`
  may still resolve calls on its former pointee. Ownership transfer
  and moved-from invalidation are outside the model.
- **Lazily created field cells carry no slot guard** (see
  [Variable cells](docs/POINTERS.md#propagation-highlights)): their recorded type is not reliable enough to guard by.
- Multiple vtable/ops targets reported for one indirect site (may-analysis).
- **Casts of struct instances to another ops type** (`svc = (IOps *)&inst`):
  the whole instance flows into the target-typed slot, so field loads on it
  resolve against the *outer* layout plus its type-matched summary — sibling
  fields at colliding positional indexes can cross into such loads (observed
  as ~2% of Dispatch-site edges on HDF test drivers).
- **Signature-guarded propagation drops cross-signature fn values** (see
  [Signature-guarded function-value propagation](docs/POINTERS.md#propagation-highlights)): calls through cells whose
  declared fn-pointer arity mismatches the stored function are not reported.
  Sites whose only reachable "targets" arrived via such wrong-type flow now
  report none (e.g. stub-side `super->X` calls behind an opaque IPC
  boundary in HDF — their baseline targets were cross-object pollution, not
  real resolutions).
- **IPC / process boundaries are only partly modeled**: OpenHarmony proxy
  operations connect to conventionally named stub handlers through synthetic
  `ipc` call edges, including reconstruction from separately indexed repositories;
  see [OpenHarmony IPC bridges](docs/MODELS.md#openharmony-ipc-bridges). Opcode dispatch,
  parcel flow and `HdfRemoteServiceObtain`-style registrations remain unmodeled.
- **`memcpy` / `memmove`**: modeled through [function models](docs/MODELS.md#function-models-configurable-summaries);
  unmodeled copier names remain invisible.
- Macro-generated identifiers may be skipped when classified as macro-like callees.
- Function pointer resolution is name/linkage based. **`dlsym` / `GetProcAddress`**: a string constant in the name argument (literal or a variable that receives one) is looked up among indexed functions of that exact name; missing symbols stay unresolved. `dlopen` that only runs `REGISTER` static constructors is the C3 factory path, not modeled here. The DSO handle is not used to restrict candidates. `sprintf` into a name buffer is unmodeled.

## Performance notes

Use a release binary for timing and start with the smallest relevant source
tree and the default export. Lower `--jobs` to limit parallel indexing.
Compare changes on fixed inputs and
record wall time, peak memory, and output coverage.
[Canonical prelude](docs/CANONICAL_SYSTEM_PRELUDE.md) · [Pinned benchmark results](docs/EVAL_REPORT.md)
