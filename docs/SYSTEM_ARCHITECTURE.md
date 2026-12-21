# System architecture

Trace separates source analysis, snapshot linking, and graph consumption. C/C++
and ECMA each produce a language-local graph. The pipeline can also reconstruct
links from saved snapshots after their source trees are unavailable.
[Migration and rollout](PIPELINE_MIGRATION.md)

## Responsibilities

| Component | Owns |
| --- | --- |
| `trace-ir` | Shared symbol and ID types, source spans, flow constraints, and the current `Program` representation. |
| `trace-preproc`, `trace-cxx` | Configured C/C++ discovery, preprocessing and line maps, lowering, translation-unit merge, and build-target ownership. |
| `trace-ecma` | JavaScript, TypeScript and ArkTS discovery, parsing, module binding, lowering, and `EcmaFacts`. |
| `trace-analysis` | PAG construction, Andersen propagation, C/C++ Function Models, and graph-level C/C++ dispatch and IPC helpers. |
| `trace-pipeline` | Source analysis plans, language-specific result handoffs, endpoint extraction and matching, and late linking of SQLite snapshots. |
| `trace-db` | Snapshot schemas, graph and catalog publication, identity and provenance persistence, and database query APIs. |
| `trace-cli` | `trace analyze`, `trace merge`, and `trace inspect`. It translates options into plans and reports results. |
| `trace-capi`, `trace-lsp` | C ABI analysis and database access, and editor call hierarchy. |

`trace-pipeline` can depend on frontends, analysis, and SQLite I/O.
`trace-analysis` and `trace-ir` are independent of SQLite. `trace-ecma`
depends on the shared IR and its frontend support. C ABI indexing currently
calls the native indexer, solver and exporter directly. [Language extensions](LANGUAGE_EXTENSIONS.md) · [C API](CAPI.md)

## Source analysis

```mermaid
flowchart LR
    CS[C/C++ sources and build configuration] --> CI[C/C++ index]
    ES[JS, TS and ArkTS sources] --> EI[ECMA index]
    CI --> CA[Native analysis]
    EI --> EA[ECMA analysis]
    CA --> CD[(C/C++ snapshot)]
    EA --> ED[(ECMA snapshot)]
    CI --> NF[Native runtime registration facts]
    EI --> EF[Managed runtime endpoint facts]
    NF --> LM[ANI and NAPI matcher]
    EF --> LM
    LM --> MC[(Mixed bundle catalog)]
    CD --> MC
    ED --> MC
```

- The C/C++ branch preprocesses and lowers translation units, merges the
  results, builds its PAG, and solves. The staged CLI gets a `CxxAnalysis`
  handoff through `Pipeline::solve_cxx`. Native export consumes the program,
  PAG, and analysis result, including any configured Function Model effects.
  [C/C++ architecture](ARCHITECTURE.md) · [Function Models](MODELS.md)
- The ECMA branch produces an `EcmaOutput` containing its own `Program` and
  `EcmaFacts`. Its `EcmaAnalysis` handoff exports the index and solved call
  graph. It currently adapts Andersen propagation with an empty native model
  set and native IPC disabled. `PipelineConfig` selects languages and analysis
  options. [ECMA frontend](ECMA.md) · [Pipeline configuration](LANGUAGE_EXTENSIONS.md#pipeline-configuration)
- A mixed source run enables ANI and NAPI with `--ecma-all`, or selects them
  individually. Native extraction runs after indexing while configured source
  tokens, original line maps and the merged index are available. ECMA projects
  its native declarations and NAPI member uses. The matchers in `bridges.rs`
  consume the projected evidence. They add cross-language edges to the
  catalog using database-scoped endpoint IDs and registration locations.
  [ANI and NAPI](ECMA.md#ani-linking-demo)

### Execution and ownership

`Pipeline::run` validates the plan, builds a `ProgramBundle`, and runs each
scheduled analysis against its own index. Analysis order affects execution
order only. The staged CLI can retry native indexing with revised include
paths before committing to the native solver. Both callers use `solve_cxx`
and the same ECMA index and analysis functions. The ECMA adapter releases
its temporary PAG after solving. Native export keeps its PAG for value-flow
queries. The native source observer lives through extraction and the returned
`PrimaryIndex` retains compact registration evidence alongside its program.

The in-memory and snapshot paths converge at `link_facts`. During source
analysis `EcmaBridgeFacts::collect` projects an `EcmaOutput`. During snapshot
linking `read_bridge_facts` supplies the persisted projections. The matcher
consumes only those typed records and the selected passes. `bundle_bridges`
projects matched endpoints to the shared catalog format.

### Lightweight runtime models

Keep registration recognition in the producing language. The native
adapter uses only the configured sources selected by the registration
observer, indexed lookup and binder sites, and existing target evidence.
Direct helper arguments and single-return lookups have bounded rules.
The ECMA adapter retains temporary receiver information in candidate files,
then uses the existing module index and ordinary call and return flows.
It releases this information before solving. A modeled JS call into ArkTS
is visible to the ECMA solver. The native export is connected later by
the catalog matcher. [Supported runtime forms](ECMA.md#ets-runtime-calls)

A new runtime pattern should have a minimal fixture, a negative case and
a reason to retain any new evidence. Prefer a small declaration, macro or
runtime rule over loading a standard library, SDK or build tree for a
bridge. Measure source-time cost separately from catalog linking.
[Stage one acceptance](PIPELINE_MIGRATION.md#stage-one-acceptance)

### Incomplete native build inputs

The native index supplies both the registration entry point and its owning
image for Node-style modules. The pipeline supplies a C++ registration macro when a Node
header is missing. Missing build metadata can leave an indexed entry point
without a loader name. Each gap belongs to source analysis. An offline run
has only the evidence captured by the producer.
[Diagnostics and header model](ECMA.md#missing-node-headers) ·
[Migration sequence](PIPELINE_MIGRATION.md#native-registration-recovery)

## Snapshot linking

`SnapshotLink::run` is the artifact-only entry point in `trace-pipeline`.
The CLI exposes both modes through `trace merge`. The input shape selects the
mode and determines its output contract.

| Mode | Input evidence | Linking policy | Publication |
| --- | --- | --- | --- |
| Native, with positional paths | One or more C/C++ SQLite databases, including native graphs with version-2 edge identities. Call-graph rows supply the baseline. Optional declaration, dispatch and IPC facts improve recovery. | The native linker validates and deduplicates inputs, remaps database-local IDs, resolves compatible external definitions, recovers member edges and reconstructs structural IPC. | One C/C++ call-graph database. It carries graph provenance, available execution contexts and sequencing, and metadata for subsequent linking. |
| Mixed, with `--cxx` and `--ecma` | One C/C++ and one ECMA analysis snapshot, each produced with `--emit-bridge-facts`. | The pipeline reads typed endpoint facts and calls the same ANI/NAPI matcher as source analysis. It validates the selected endpoints against the staged snapshots. | A directory with `trace.cxx.db`, `trace.ecma.db`, and `trace.meta.db`. Graph rows remain inside their original language snapshots. |

Both modes consume database contents. They reuse the existing graphs and
linking evidence without reading source files or starting a solver. Details
of native resolution, including weak symbols, overloads, provider-scoped
virtual dispatch and IPC, belong to the native linker contract. Runtime ABI
evidence and supported registration forms belong to the ANI/NAPI contract.
[Native linking rules](ANALYSIS.md#invariants-and-linking-rules) · [Runtime evidence](ECMA.md#link-independent-snapshots)

### Evidence and identity

| Evidence | Producer | Consumer |
| --- | --- | --- |
| Native call graph and language-local flow | Native analysis and exporter | Source-level queries consume the original export. Native linking reads the complete graph, including `raw_*` relations where available. |
| C/C++ linking facts | Native exporter | Native linking uses class views, dispatch queries, IPC senders and interface facts to connect graphs. |
| Native runtime registrations | Configured C/C++ index and ANI/NAPI extractors | The bridge matcher uses scoped owner/member or module/export facts and original registration sites. |
| Managed endpoints | ECMA index | The bridge matcher uses native declarations and NAPI member identities. |
| Bundle membership and bridge rows | SQLite catalog exporter | Readers join an endpoint by database ID and function ID. The catalog records member digests and stable keys. |

A native linked graph assigns stable call-edge IDs and keeps origin metadata
for staged and overlapping inputs. Function and site row IDs are scoped to
their database. In a mixed catalog, the member digest scopes each endpoint
and the registration span points to the original C/C++ source.
[Stable IDs](ANALYSIS.md#stable-merged-call-edge-ids) · [Runtime bridge evidence](SQLITE_SCHEMA.md#runtime-bridge-evidence)

### Publication and readers

Native linking validates input schemas and reads inputs in read-only mode.
It verifies the staged output before replacing the destination. The resulting
graph supports call queries and C/C++ editor call hierarchy. Source-level
value slices use the original analysis databases.

Mixed publication stages copies of the member snapshots, checks their
identities and bridge references, and publishes the catalog last under a
writer lock. Do not replace a bundle while a reader is inspecting it:
`trace inspect callgraph` compares each member's identity and schema against
the opened catalog and fails on a mismatch. Rerun the query after publication
finishes. The command opens the member snapshots named by the catalog and
traverses their local edges and ANI/NAPI links. The query scopes every
function by its member database and reads ordinary neighbors on demand. The
C/C++ editor reader opens an individual native snapshot
or a native linked graph. [Native schema contract](SQLITE_SCHEMA.md#native-linker-inputs-and-output) · [Bundle publication](ECMA.md#sqlite-snapshots) · [LSP](LSP.md)

## Semantic IR boundary

The current common boundary consists of separate analyzed graphs and typed,
purpose-specific linking facts. The existing `Program`, PAG, and Function
Models support language-local analysis behind the source-side handoffs.
Snapshot linking handles interface resolution and produces graph connections.
Proposed cross-language value analysis needs additional ABI-validated value
bindings and is a separate migration milestone.
[Migration and rollout](PIPELINE_MIGRATION.md)
