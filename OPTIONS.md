# Command-line options

Use `trace analyze` to build SQLite snapshots, `trace merge` to link saved
snapshots, and `trace inspect` to query a language database. The installed
binary lists the options it accepts with `trace <command> --help` and
`trace inspect <DB> <subcommand> --help`. Use `trace --version` to identify
the build that produced your results.

[Quick start](README.md#quick-start) · [Upgrade from 0.2.x](docs/PIPELINE_MIGRATION.md) · [SQLite schema](docs/SQLITE_SCHEMA.md)

- [Analyze](#trace-analyze) and [C/C++ export modes](#cc-export-modes)
- [Merge](#trace-merge) native or mixed snapshots
- [Inspect](#trace-inspect) saved graphs and [choose an output format](#graph-output-formats)

## Build from source

```sh
cargo build --locked --release -p trace-cli
```

The executable is `target/release/trace` (`trace.exe` on Windows). Add
`--features mimalloc` to opt into mimalloc on supported source builds.
Prebuilt binaries use the system allocator. See the
[performance report](docs/EVAL_REPORT.md#ability-runtime-acceptance-and-performance)
and [PGO experiments](docs/PGO.md) for build comparisons. The
[C API](docs/CAPI.md) and [editor language server](docs/LSP.md) have separate build
targets.

## `trace analyze`

Analyze C/C++ (`.c`, `.cpp`, `.cc`, `.cxx`) and/or ECMA (`.ets`, `.ats`, `.ts`, `.js`)
sources under `TARGET` and write results to SQLite.

Start with `--canonical-system-headers` in a bare checkout for a lightweight
native run, especially on a large tree. For ArkTS with native code, combine
it with `--ecma-all --bundle DIR`. Reserve compilation commands for small
projects or focused checks that require exact build settings. Use `--explore`,
GN define reports, and other configuration options when investigating a
specific gap. If build metadata activates configured indexing, inspect the
warning and choose a bare source scope for the canonical pass.
[HDF and ArkCompiler examples](README.md#examples) · [Standalone ArkTS](README.md#standalone-arkts-analysis) · [Choosing higher-precision options](FAQ.md#when-should-i-use-compilation-commands-or-explore)

```text
trace analyze [OPTIONS] <TARGET>
```

| Option | Description |
|--------|-------------|
| `<TARGET>` | Root directory to scan recursively, or a single source file. |
| `-o`, `--output <PATH>` | Output database path. Default: `trace.db`. For ECMA-only runs this is the ECMA database; C/C++-only runs keep the historical single-database format. |
| `--languages <LIST>` | Select `cxx` (default), `ecma`, or both with `all` or `cxx,ecma`. `c++` and `cpp` are aliases for `cxx`. `js`, `ts`, and `arkts` all select the ECMA frontend. Mixed runs require `--bundle`. |
| `--ecma-all` | Select C/C++ and ECMA and enable all implemented bridge passes. Requires `--bundle DIR`. |
| `--bundle <DIR>` | Write the catalog and one database per selected language into `DIR`. Requires ECMA analysis and conflicts with `-o`. |
| `--link-ani` | Link ArkTS native declarations to C++ ANI registrations in a mixed bundle. See the [ANI demo](docs/ECMA.md#ani-linking-demo). |
| `--link-napi` | Link ECMA calls to registered OpenHarmony NAPI functions in a mixed bundle. See the [NAPI demo](docs/ECMA.md#napi-linking-demo). |
| `--emit-bridge-facts` | Include versioned ANI and NAPI endpoint evidence in a standalone language database. Conflicts with `--bundle`. |
| `--ecma-api-root <DIR>` | Index an additional ECMA API directory. Repeat to add more roots. |
| `--include <PATH>` | Add a preprocessor `#include` search path. Repeatable. |
| `--apply-include-candidates` | Apply suggested include roots and rerun indexing until there are no additional candidates. See [missing-header guidance](docs/PREPROCESSOR.md#missing-header-guidance). |
| `-D <NAME>` | Define preprocessor macro `NAME=1`. Repeatable. |
| `-D <NAME=VALUE>` | Define macro with explicit value. Repeatable. Overrides the language predefines (`__cplusplus`, `__STDC_VERSION__`, `__STDC__`) when the name matches. |
| `--compile-commands <PATH>` | Compilation database to read. Default: auto-discovery at the target root, then `build/`; otherwise root `compile_flags.txt`. |
| `--require-local-inputs` | Reject native headers and build metadata, and ECMA sources and API roots, outside the target tree. For a single input file, use its parent as the boundary. |
| `--system-includes` | Query the compiler for its effective system header search paths. Off by default. |
| `--canonical-system-headers` | Lower the compiler-default standard headers once, as one shared prelude per language, instead of per translation unit (bare-tree only; implies `--system-includes`). Every unit starts from the prelude's macros and project headers keep the default sharing rules, at close to default-mode cost. One standard-library configuration stands for all units. See [design](docs/CANONICAL_SYSTEM_PRELUDE.md) and [measurements](docs/EVAL_REPORT.md#canonical-prelude-at-default-mode-cost-2026-11-16). |
| `--canonical-project-headers` | Lower project headers once into the shared canonical header IR and lower each translation unit without a per-TU project-header preamble (implies `--canonical-system-headers`; bare-tree only; experimental). Trades translation-unit-local project-header typing for lower indexing cost and memory on header-heavy trees. See [canonical project headers](docs/CANONICAL_SYSTEM_PRELUDE.md#canonical-project-headers). |
| `--canonical-project-declarations` | Include directly included project headers as a compact declaration/type preamble during canonical-project TU lowering (implies `--canonical-project-headers`; bare-tree only; experimental). Recovers some member/overload typing at low cost but can amplify unresolved overload fan-out on large trees; see [evaluation notes](docs/EVAL_REPORT.md#declaration-preamble-and-allocator-memory-follow-ups-2026-12-24). |
| `--compiler-predefines` | Import allowlisted compiler identity and target macros. Off by default; see [macro sources and precedence](docs/PREPROCESSOR.md#compiler-predefined-macros-230). |
| `--compiler <EXECUTABLE>` | Explicit fallback driver for sources without a usable compilation command; requires `--compiler-predefines` or `--system-includes`. |
| `--compiler-arg <ARG>` | Repeatable supported fallback compiler configuration option; requires `--compiler`. |
| `--link-commands <PATH>` | Link commands database to read, establishing which sources each program links. Default: auto-discovery (`link_commands.json` at the target root or `build/`, link entries in the compilation database, or a CMake File API reply). Enables per-program weak-symbol resolution; see [link targets and weak symbols](docs/ANALYSIS.md#link-targets-and-weak-symbols). |
| `--jobs <N>` | Parallel jobs for indexing (parse + lower). Default: logical CPU count. |
| `--timeout-secs <N>` | Watchdog: abort the process after N seconds (exit 124). Useful when probing hang-prone trees. |
| `--full-export` | Export full IR detail: all types, all variables, PAG `locations`. Slower and produces a larger database. |
| `--debug-points-to` | Retain points-to sets during analysis and export the `points_to` debug table and the `locations` it references (requires PAG in memory). |
| `--models <FILE>` | Load TOML function-behavior summaries (parameter flow, accessor getters, callbacks, IPC) and noise macro lists. Repeatable; later files override earlier entries and built-ins. Project IPC shortcuts such as DataShare `OpenFile` are opt-in; see [missing-framework fallbacks](#missing-framework-fallbacks) and the [model format](docs/MODELS.md#configuration-format). |
| `--ignore-macro <NAME>` | Ignore expansions of the named macro during AST lowering (repeatable). Glob wildcards (`*`) are supported (e.g. `--ignore-macro 'LOG*'`). Suppresses boilerplate call sites, temporary variables, and flow constraints. |
| `--ignore-logging` | Preset flag to ignore common OpenHarmony and standard logging macros (`HILOG_*`, `TAG_LOG*`, `HIVIEW_LOG*`, `MEDIA_*_LOG`, `LOGD`, `LOGI`, `LOGW`, `LOGE`, `LOGF`). |
| `--no-test-partition` | Disable the [bare-tree test partition](docs/ANALYSIS.md#declaring-header-eligibility). |
| `--test-dir <NAME>` | Replace the partition’s directory names (repeatable). Defaults, validation, and precedence: [Declaring-header eligibility](docs/ANALYSIS.md#declaring-header-eligibility). |
| `--dep <PATH>` | Treat a directory as a dependency root: a tree the target builds against but that is not under analysis (repeatable). Its headers contribute declarations — types, class definitions, inheritance, prototypes, declared return types — while its sources are never translation units. Function bodies and variable initializers are skipped during lowering, so they contribute no call sites or value flow. See the note below. |
| `--explore` | Enable bounded conditional-variant exploration. Discovers candidate macro definitions from project GN files (`BUILD.gn`, `*.gni`), evaluates semantic feasibility of excluded `#if`/`#ifdef`/`#elif` arms, preprocesses and lowers feasible variants independently, and unions their facts into the merged program (preserving body and call facts plus struct fields across configurations; conditional signatures retain the base arity, see [limits](docs/USAGE.md#limits-of---explore)). Off by default. |
| `--explore-budget <N>` | Maximum additional configurations per translation unit (default: 4). Budget diagnostics count omitted candidate activation goals, not proven reachable configurations. |
| `--sequencing` | Record a compact call-order control-flow graph per function body beside the call graph, for call-sequence queries. The call graph, points-to and argument flow are unchanged. Off by default. See [call sequencing](docs/USAGE.md#call-sequencing-control-flow-sidecar). |
| `--no-ipc` | Disable automatic IPC bridge detection and any loaded `ipc` function models. Bridge edges are synthetic (`resolution = 'ipc'`, `call_site_id = NULL`). DataShare `OpenFile` requires an explicit `--models` file; prefer the [source-backed workflow](#cross-project-analysis-with-framework-sources) when framework sources are available. See [IPC rules](docs/MODELS.md#openharmony-ipc-bridges). Service IDL and the HDI C++ IPC subset synthesize declarations-only interface/proxy/stub headers; HDI methods may omit a return type. See [IDL-generated interfaces](docs/CXX.md#idl-generated-interfaces) for signatures, pairing and dialect limits. |
| `--solve-budget-pops <N>` | Solver work budget in worklist pops. Default derives from the PAG constraint count (`800000 + 6×constraints`), so normal trees converge and huge ones finish instead of stopping at a partial result; `0` = unlimited. `TRACE_SOLVE_BUDGET_POPS` overrides it for experimentation. A truncated run is recorded, not silent: `analysis_run.options_json.solver_partial`, an `analyze`-stage diagnostic, and a `trace inspect` warning. |
| `--solve-budget-secs <N>` | Solver wall-clock budget in seconds (default: off; `0` = no time limit). Checked periodically, so lead time can overshoot by up to one checkpoint, and the stop point varies with machine load. |

OpenHarmony IPC bridging recognizes proxy operations that send through
`SendTransactCmd` helpers as well as direct `SendRequest` calls, including
separately indexed proxy/stub repositories combined with `trace merge`.
Re-index older proxy-side databases to export the newly recognized senders.
See the [IPC matching rules](docs/MODELS.md#openharmony-ipc-bridges) and
[ability-runtime verification](docs/EVAL_REPORT.md#ipc-sends-through-sendtransactcmd--2026-11-06).

Epoll event-data flow is modeled by default: registrations through `epoll_ctl`
feed buffers returned by `epoll_wait`, `epoll_pwait` and `epoll_pwait2`, so
indirect dispatch and upward value tracing can cross the registration/wait
boundary. See [Epoll event data](docs/MODELS.md#epoll-event-data) for the
approximation and configurable wrapper effects.

**Progress output** (stderr):

```text
discover: 618 TUs, 200 headers under /path
include-graph: 818 files, 1200 include edges
warm: 1/90 /path/foo.h
parse: 0 orphan headers, 618 TUs (jobs=8)
index: 24.2s (618 files, 11442 functions, 48406 flow)
analyze: 0.3s (25478 edges, 3468 indirect)
export: 0.1s
analysis complete: 11442 functions, 25478 call edges, 25803 arg-flow edges -> trace.db
```

SQLite export builds most secondary indexes after loading rows, before committing
and publishing the database, to reduce bulk insertion work.

Without build metadata, indexing spills large preprocessed source text
and LineMaps to automatically cleaned temporary files and loads them for
parsing. Discovery drops payloads that the settle pass must rebuild. After
header lowering, settled TUs can release frozen header expansions and raw
source copies before the ordered merge. Parallel parsing reserves estimated
source bytes until each unit has merged, with a byte budget and a count safety
cap. Small units can run further ahead of a slow unit; workers still wait when
either limit fills. Compilation-command indexing retains its previous source-count
limit. See
[Parsing memory limits](docs/PERFORMANCE_REVIEW.md#6-make-parsing-memory-limits-independent-of-cpu-count).
Cached header type tables
discard lowering-only indexes and layouts once their merge descriptors are
ready. Type tables share immutable descriptors across headers and TUs while
retaining local IDs. On Linux/glibc, indexing returns freed heap pages at phase
boundaries and between ordered TU merge batches. On macOS `analyze` runs
under libmalloc's space-efficient mode, which holds the peak footprint at
the live heap size for a few percent of wall time on large trees: it
re-executes itself once with `MallocSpaceEfficient=1` (same pid and
`argv[0]`). A `MallocSpaceEfficient` already set to `0` or `1` is
respected, so `MallocSpaceEfficient=0 trace analyze …` keeps the default
allocator; an empty or invalid value, which libmalloc warns about on every
run, is replaced. `inspect` never re-executes, nor does a build with the
`mimalloc` feature. The mode in effect is the `malloc:` line at the start
of the progress output. See
[memory measurements](docs/EVAL_REPORT.md#compacting-cached-header-type-tables--2026-09-28),
[macOS space-efficient malloc](docs/EVAL_REPORT.md#macos-space-efficient-malloc--2026-09-30),
the [memory investigation](docs/MEMORY_PROFILE.md), and the
[macOS measurements](docs/PERFORMANCE_REVIEW.md#incremental-per-tu-ir-cache-macos-measurements-and-decision-175)
(`scripts/profile_memory_macos.py`; on macOS compare `phys_footprint`, not RSS).

**Examples**

```bash
# First pass on an unconfigured C/C++ checkout
trace analyze ./my_app --canonical-system-headers -o /tmp/app.db

# Debug pointer analysis
trace analyze ./my_app -o /tmp/debug.db --debug-points-to --full-export

# Use per-file build settings for a focused analysis
trace analyze ./my_app --compile-commands ./out/compile_commands.json -o /tmp/app.db

# Explicit target compiler macros; compiler receives empty input only.
trace analyze ./my_app --compiler-predefines --compiler clang \
  --compiler-arg=--target=aarch64-linux-gnu -o /tmp/app.db
```

See the [HDF example](README.md#hdf-cc-call-graph-and-call-order) for a
checkout-based command using include roots and sequencing.

**Notes**

- **`.c` and `.cpp`-family files** are indexed as translation units. Reached headers use their include context. Eligible orphan project headers can be indexed separately. Each unit starts with its language's predefined macros. See [preprocessing phases](docs/PREPROCESSOR.md#phases) and [C++ support](docs/CXX.md).
- Database positions refer to **original** files. Calls spelled in macro replacement lists retain both the spelling position and the outer invocation position. See [call source locations](docs/ANALYSIS.md#call-source-locations).
- **C++ parser adaptation** — GNU visibility attributes before `extern "C"` are recovered during indexing, preserving source positions and external function identity. See [C++ parse-input normalization](docs/CXX.md#c-parse-input-normalization) for recognized spellings and limits. Re-analyze existing databases to apply the fix.
- **Compilation database** — automatically reads `compile_commands.json` at the target root, then `build/compile_commands.json`, or an explicit `--compile-commands PATH`. Each entry supplies its working directory, ordered `-I`/`-iquote`/`-isystem` paths, ordered `-D`/`-U`, `-include`, and `-x`/`-std`. MSVC `cl`/`clang-cl` preprocessing switches (`/I`, `/D`, `/U`, `/FI`, `/TC`, `/TP`, `/Tc`, `/Tp`, `/std:`) are also supported. All applicable commands for a source contribute facts, even without `--explore`; link-object membership restricts them to their target. CLI `--include` paths precede database `-I` paths and CLI `-D` values override database macros. When no JSON database is selected, root `compile_flags.txt` supplies shared flags to every discovered source (the parent directory for a single-file analysis). It contains one literal argument per line, preserving spaces; relative paths use its directory. The formats are never combined. Unreadable or malformed flags produce configuration diagnostics and fall back to inferred configuration. Files without a usable entry retain inferred configuration; a database is never required. See [compilation database support](docs/USAGE.md#compilation-databases-62).
- **Compiler predefines** — `--compiler-predefines` imports a documented allowlist from the compilation-command driver, or an explicit `--compiler` fallback. Missing or unsupported compiler context produces configuration warnings without guessing a host compiler. See [macro sources, supported drivers and precedence](docs/PREPROCESSOR.md#compiler-predefined-macros-230).
- **System headers** — `--system-includes` queries the compilation command's compiler for its effective search paths, with results cached by compiler and configuration. Sources lacking a usable compilation command or explicit compiler share one project fallback compiler: GCC first, then Clang. With `--compiler-predefines`, this implicit fallback supplies header paths only; macro discovery still requires compiler context. Reached system headers contribute declarations and macros as dependencies. Explicit `-isystem`, `-idirafter`, and library-supplied system paths continue to work without the flag. See [compiler include discovery](docs/PREPROCESSOR.md#compilation-database-options-62). Bare-tree indexing shares compatible expansions, lowered declaration units and recurring assembled header preambles, including extensionless standard headers; its [cache contract](docs/PREPROCESSOR.md#shared-system-header-bundles) describes context-sensitive fallbacks. Indexing also shares raw tokens, compacts temporary source maps, and [reuses parsed syntax](docs/CXX.md#indexing-syntax-reuse). See [post-review system-header measurements](docs/EVAL_REPORT.md#performance-recheck-after-review-fixes--2026-10-27).
- **Unresolved headers** — analysis prints a bounded summary with file/line examples and target SDK, compiler, dependency and include-path guidance. Matching indexed files provide search-path evidence; other files' availability remains unknown. Original warnings remain in the database. `--apply-include-candidates` applies the proposed include roots and repeats indexing, retaining the final diagnostics. See [missing-header guidance](docs/PREPROCESSOR.md#missing-header-guidance).
- **GN target inference** — automatic bare-tree target discovery follows the [target inference contract](docs/ANALYSIS.md#link-targets-and-weak-symbols).
- **Link targets and weak symbols** — `--link-commands PATH`, auto-discovered `link_commands.json`, mixed compilation/link databases, and CMake File API replies establish target scopes. Strong definitions override weak fallbacks only in targets that contain them; shared sources retain separate bindings per target. See [resolution rules and limitations](docs/ANALYSIS.md#link-targets-and-weak-symbols).
- **`static` functions** (internal linkage) and **file-scope `static` variables** are resolved within the defining translation unit. **`static` locals** inside functions are tracked as `fn_static` storage.
- **Dependency roots (`--dep <PATH>`)** separate what the target *uses* from what it *is*. A dependency's headers are reached and merged for their declarations — smart-pointer wrappers such as `sptr<T>`, base classes, external interfaces — so a wrapper-typed receiver resolves on the wrapped class rather than producing an edge on the wrapper. Its sources are never translation units, its unreached headers are never indexed as standalone units, and a body written in a dependency header merges as a declaration (`is_defined = 0`) with no call sites, locals, value flow or return flow. Files and functions from a dependency root export with `is_dep = 1`; `trace inspect calls --exclude-deps` drops the edges that touch them. A dependency root nested inside the analysis root is fine; one that contains or equals it is rejected at startup, since every source would become a dependency and nothing would be left to analyze.

### C/C++ export modes

| Mode | Flags | Database contents |
|------|-------|-------------------|
| **Minimal** (default) | *(none)* | `analysis_run`, `files`, `functions`, filtered `call_sites`, `call_edges`, `arg_flow_edges`, `execution_contexts`, PAG-referenced variables, flow graph (`flow_nodes` / `flow_edges` / `flow_memory_access`), `diagnostics`. |
| **Full IR** | `--full-export` | Minimal plus all `types`, all `variables`, PAG `locations`. |
| **Points-to debug** | `--debug-points-to` | Adds `points_to` and `locations` tables (and retains PAG during analysis). Use with `--full-export` for complete debug dumps. |
| **Call sequencing** | `--sequencing` | Adds the call-order graphs (`cfg_*` tables) to either mode above; without the flag those tables are empty. See [call sequencing tables](docs/SQLITE_SCHEMA.md#call-sequencing-tables). |

The flow-graph tables are always exported because `trace inspect dataflow`
queries them directly.

#### Call site export filter

`call_sites` rows are written when any of the following holds:

- The site has at least one **`call_edge`**.
- The site has at least one **`arg_flow_edge`**.
- The site is an **indirect** call (`is_direct = 0`), including unresolved function-pointer calls.
- A call-order event names the site (`--sequencing` only), so every site `trace inspect sequence` shows can be joined.

So unresolved indirect sites (e.g. `sbuf->impl->readBuffer` before a fix) still appear in `call_sites` even with zero `call_edges`.

## `trace merge`

Link previously analyzed SQLite snapshots. Positional C/C++ inputs produce a
unified cross-repository call graph. A C/C++ and ECMA pair with runtime endpoint
evidence produces a mixed bundle. See the [snapshot linking architecture](docs/SYSTEM_ARCHITECTURE.md#snapshot-linking)
and [CLI and SQLite migration guide](docs/PIPELINE_MIGRATION.md#breaking-changes-in-030).

Install the `trace` binary from `trace-cli` and invoke its `merge` subcommand
in scripts that previously used the standalone linker. Existing native linked
graphs remain readable for graph queries. Rebuild legacy stages from their
original analysis snapshots before linking them again.

```text
trace merge <INPUT_DBS>... [-o <OUTPUT_DB>] [-v]
trace merge --cxx <NATIVE_DB> --ecma <ECMA_DB> --bundle <DIR> [-v]
```

| Option | Description |
|--------|-------------|
| `<INPUT_DBS>...` | Native analysis snapshots or native graphs with version-2 edge identities. |
| `--cxx`, `--ecma` | A native and an ECMA analysis snapshot created with `--emit-bridge-facts`. |
| `--bundle <DIR>` | Publish both members and the mixed catalog. |
| `-o`, `--output <PATH>` | Target unified SQLite database path. Default: `unified.db`. |
| `-v`, `--verbose` | Show unresolved external and weak-override details in native mode. In mixed mode, print bridge diagnostics in addition to coverage summaries. |

Mixed linking runs both ANI and NAPI. Pass all three named options together.
Use positional inputs with `-o` for a native graph. For mixed inputs see the [bridge evidence and bundle workflow](docs/ECMA.md#link-independent-snapshots).
NAPI analysis automatically models C++ `NAPI_MODULE` when `node_api.h` is
missing. A unique GN shared-library hint can identify the module in a source
checkout. [Bridge coverage and diagnostics](docs/ECMA.md#bridge-coverage)
explain the counts. Run `python3 scripts/check_runtime_bridges.py ~/arkcompiler_runtime_core`
after a debug CLI build for a seven-file check without an SDK or compilation database.

**Native graph linking**

- Ingests and remaps files, link targets, functions, call sites, call edges, and execution contexts across input databases (an input exported before `execution_contexts` existed contributes none and is named in a `MissingExecutionContexts` diagnostic).
- Keeps `call_edges.id` stable when unchanged input databases are added or reordered. The version-2 format assigns new 63-bit IDs. Rebuild earlier linked graphs from the original analysis databases and refresh cached edge references. [Migration steps](docs/PIPELINE_MIGRATION.md#move-existing-workflows) Linker-only metadata preserves original target, function and call-site identities through later merges. Overlapping inputs such as `A + merge(A, B)` unify those rows before deduplicating edges, preserving call chains, execution contexts and sequencing. Other row IDs remain local to each output; see the [identity contract and scope](docs/ANALYSIS.md#stable-merged-call-edge-ids) and [metadata schema](docs/SQLITE_SCHEMA.md#merged-identity-metadata).
- Identifies input snapshots by a SHA-256 content digest stored in `database_identity`, computing it read-only for older databases. Moving, renaming or copying a database preserves its merged edge IDs; copies with the same identity contribute once. See [database identity](docs/SQLITE_SCHEMA.md#database-identity).
- Carries the call-order graphs of inputs analysed with `--sequencing`, remapped; a shared header body keeps one graph per distinct body, as `trace analyze` keeps configuration variants. `options_json.call_sequencing` is `true` when every input was sequenced, `false` when none was and `"partial"` otherwise, which `trace inspect sequence` reports; see the [linker schema contract](docs/SQLITE_SCHEMA.md#native-linker-inputs-and-output).
- Shared header declarations deduplicate across link images; definitions retain each image's ownership and outgoing calls. Project-file ownership (`is_dep = 0` in any input) propagates to all copies; see [database linker header copies](docs/ANALYSIS.md#database-linker-header-copies).
- Re-links `external` call edges (`functions.is_defined = 0` or `call_edges.resolution = 'external'`) against matching exported definitions (`is_defined = 1`, `linkage = 'external'`) from other repositories, updating edge resolution to `direct` or `ambiguous`, while preserving original non-direct resolutions (`indirect` and `ipc`).
- **May-analysis over-approximation**: External calls retain edges to every selected definition, including each image's copy of a shared header body. Distinct source origins make the call ambiguous; shared-origin copies retain a resolved classification. Deduplicates call edges per call site to eliminate duplicate edges.
- Keeps internal-linkage (`static`) functions file-scoped and preserves resolved definitions in known link images; see [native linking rules](docs/ANALYSIS.md#invariants-and-linking-rules) for weak-symbol precedence and ambiguous matches.
- Uses normalized parameter types, known C++ reference bindings, and allocator template identity in `functions.signature` to disambiguate overloads. Recorded nominal class template arguments are available for matching even when the explicit class specialization is absent. The ` <specialized-fixed<args>>` and ` <specialized-pack<args>>` markers preserve known primary provenance, concrete type and integral-literal defaults, and known empty packs. Cross-version matching respects recorded integral argument types and keeps template candidates for unmarked allocator declarations. When template arguments remain unresolved, a recorded specialization can be a candidate while the linker keeps an ambiguous edge to the original target. A matching strong definition takes precedence over weak incomplete candidates when the caller's fixed-arity specialization is fully recorded. Equivalent legacy padding participates in definition selection and diagnostics. Shared-header copies remain reachable across exporter versions, including legacy empty-pack copies identified by source position. See [function signature storage](docs/SQLITE_SCHEMA.md#functions) for matching and strength rules.
- Prevents accidental overwriting of any input database when specifying `-o`.
- Opens inputs read-only and publishes through a unique temporary file beside the output. Failed merges clean up staging files and preserve the existing destination.
- Linker output supports call graphs, call chains, and editor call hierarchy. It leaves the variable, arg-flow, points-to and PAG/provenance tables empty; call-site variable bindings remain NULL. Dataflow inspection requires an original analysis database or a new analysis of the combined source tree; see the [linker schema contract](docs/SQLITE_SCHEMA.md#native-linker-inputs-and-output).
- The completion summary reports reconstructed IPC bridges and member calls. Even a single-input merge can recover inherited member calls absent from the source analysis; see [native linking rules](docs/ANALYSIS.md#invariants-and-linking-rules).
- Existing indirect and IPC edges are retained. New exports carry deduplicated declaration facts so the linker can recover cross-repository virtual overrides and IPC proxy/stub pairs without running pointer analysis. Names, type shapes and dispatch queries are shared through relational linking tables. Version-3 facts also preserve provider-specific final boundaries and guessed parameter types; version-1 JSON and version-2 tables remain readable. Inputs without linking facts produce an incomplete-reconstruction diagnostic; merged outputs retain facts for later merges. See [native linking rules](docs/ANALYSIS.md#invariants-and-linking-rules) and the [optional metadata schema](docs/SQLITE_SCHEMA.md#native-linker-inputs-and-output). New targets that require cross-project pointer propagation remain outside the native linking contract.
- Identifies and reports link diagnostics:
  - **Collisions**: Multiple strong definitions of the same symbol and signature from distinct source origins across different repositories (`MultipleDefinitions`).
  - **Unresolved externals**: External function calls that remain unresolved in all merged repositories (`UnresolvedExternal`).
  - **Weak symbol overrides**: Weak definitions superseded by strong definitions across repositories (`WeakOverride`, scoped to cross-repository overrides).
  - **Inputs without execution contexts**: Inputs that have no `execution_contexts` table (`MissingExecutionContexts`).
  - **Inputs without call sequencing**: Inputs analysed without `--sequencing` when another input was (`MissingSequencing`).

### Cross-project analysis with framework sources

**Prefer separate indexing and `trace merge` when the framework/service
implementation is available.** Each repository contributes its function bodies,
and the combined declaration facts recover possible cross-project member and
IPC paths. The DataShare `OpenFile` rule is opt-in and is unnecessary for this
workflow. Analyze these inputs without that fallback: merging retains summary
edges already present in an input database.

For example, with media-library and DataShare source checkouts:

```bash
cargo build --release -p trace-cli

# Index each repository's implementations, without the DataShare summary.
target/release/trace analyze /path/to/multimedia_media_library \
  --jobs 8 --ignore-logging -o /tmp/media.db
target/release/trace analyze /path/to/distributeddatamgr_data_share \
  --jobs 8 --ignore-logging -o /tmp/datashare.db

# Reconstruct calls and IPC bridges from the combined source facts.
target/release/trace merge /tmp/media.db /tmp/datashare.db -o /tmp/combined.db

# Include enough depth for the helper/controller/proxy/stub route.
target/release/trace inspect /tmp/combined.db callchain \
  --from 'OHOS::Media::MediaLibraryManager::OpenAsset' \
  --to 'OHOS::AbilityRuntime::MediaDataShareExtAbility::OpenFile' --depth 10 --limit 1
```

These commands work on bare checkouts. Supply each project's matching
`--compile-commands` and `--include` paths when available to improve declaration
and receiver resolution. Add further projects by analyzing them into their own
databases and passing those databases to `trace merge` too.

A framework whose implementation you want to navigate needs its own analysis
database. `--dep` supplies declarations from external headers; its function
bodies and source files are excluded from that analysis. Merged databases
support call-graph navigation; keep the original analysis databases for
argument/value-flow queries. See the [native linking contract](docs/SQLITE_SCHEMA.md#native-linker-inputs-and-output).

### Missing-framework fallbacks

When only SDK/dependency headers are available, use `--include` and `--dep`
to supply type, inheritance and function declarations. When an unavailable
implementation has known behavior, an explicit `--models` file can summarize
memory operations, callbacks, accessor getters or an IPC boundary. Built-in libc
and callback models load automatically; **the DataShare `OpenFile` shortcut does
not**.

For a bodyless framework accessor such as `ops_t *get_ops(Driver *d)`, use
`return_field` to connect the result to the named member of each caller's
object. The same model handles a getter that returns `&d->ops` when the
member is an `ops_t` and a getter that loads `d->ops` when the member is an
`ops_t *`.

```toml
[[model]]
name = "get_ops"
effects = [ { kind = "return_field", param = 0, field = "ops" } ]
```

The getter must declare a pointer-like return type. An indexed body suppresses
the model, and a null literal in the modeled argument contributes no field flow.
For argument numbering and member lookup, see the
[modeling recipes](docs/MODELS.md#modeling-recipes-examples).

For a media-only analysis with indexed provider implementations, save this
optional fallback as `datashare-fallback.toml`:

```toml
[[model]]
name = "OHOS::DataShare::DataShareHelper::OpenFile"
effects = [
  { kind = "ipc", target = "OHOS::DataShare::DataShareStub::OpenFile" }
]
```

```bash
target/release/trace analyze /path/to/multimedia_media_library \
  --models datashare-fallback.toml --jobs 8 --ignore-logging -o /tmp/media.db
```

This connects a bodyless helper to eligible stub implementations already
indexed in the media project. It conservatively retains possible providers and
overloads; URI routing and parcel/value flow remain unmodeled. Use the
[source-backed workflow](#cross-project-analysis-with-framework-sources) when
the framework can be indexed. Re-analyze previously modeled inputs without
the DataShare fallback to obtain that source-backed view.

Matching, body/override precedence and disabling rules are specified in
[DataShare sources and fallbacks](docs/MODELS.md#datashare-sources-and-fallbacks).

## `trace inspect`

Query an existing language database. `calls` reads C/C++ and ECMA graphs.
Use `callgraph` with `trace.meta.db` to follow mixed language bridges.
Source-level dataflow and sequencing require their native
analysis capabilities. [SQLite inspection requirements](docs/SQLITE_SCHEMA.md#cli-inspection)

### `trace inspect calls`

```text
trace inspect <DB> calls [--from FN] [--to FN] [--file SUBSTR] [--exclude-deps]
    [--callgraph-filter FILE]
```

C/C++ output includes the callee's definition file when available, which is
useful for distinguishing same-name functions.

| Option | Description |
|--------|-------------|
| `<DB>` | Path to SQLite file produced by `trace analyze`. |
| `--from <FN>` | Filter edges where the **caller** name equals `FN` or ends with `::FN` (C++ qualified methods). `_` and `%` in `FN` are literal, not `LIKE` wildcards. |
| `--to <FN>` | Filter edges where the **callee** name equals `FN` or ends with `::FN`. Same escaping as `--from`. |
| `--file <SUBSTR>` | Filter ordinary edges by call-site or callee file; synthetic edges by caller or callee definition file. `/` and `\` are interchangeable. |
| `--callgraph-filter <FILE>` | JSON file listing regex patterns over function names; edges whose caller and callee both fail to match are hidden. |
| `--exclude-deps` | Hide call edges whose caller or callee comes from a dependency root (`is_dep = 1`). Requires dependency flags in the input database. |

The filters may be combined. The listing shows `call_edges`. See the
[SQL query for unresolved indirect sites](docs/SQLITE_SCHEMA.md#unresolved-indirect-call-sites) to inspect sites without edges.

**Examples**

```bash
trace inspect /tmp/hdf.db calls --from NetIfSetAddr
trace inspect /tmp/hdf.db calls --from HdfSbufReadBuffer
trace inspect /tmp/hdf.db calls --to LiteNetSetIpAddr
```

When the full call graph is too large but you only care about a handful of
functions (e.g. memory-related ones), pass a filter config and only edges whose
caller or callee matches are printed. The database and analysis stay untouched;
the filter is purely a display adapter.

```json
{ "functions": ["malloc", "free", "calloc", "realloc", "memcpy", "memset"] }
```

```bash
trace inspect /tmp/hdf.db calls --callgraph-filter mem.json
```

### `trace inspect callgraph`

Print the transitive callees or callers of the function containing a line.

Pass `trace.meta.db` to follow ANI and NAPI bridges in either direction. Keep
the member snapshots beside the catalog. The reader verifies both member
identities and locates the start function by file and line. Do not replace
the bundle while the query runs; a member changed during inspection fails the
identity check, and you can rerun the command after publication finishes.
Use a longer `--file` substring when both languages match. Cross-language
edges carry an `ani` or `napi` label and the registration location. In JSON
output, node IDs are scoped to the query and node details identify the
language. [Mixed call graph example](docs/ECMA.md#ani-linking-demo)

```text
trace inspect <DB> callgraph --file SUBSTR --line N [--depth N] [--direction down|up]
```

| Option | Description |
|--------|-------------|
| `--file <SUBSTR>` | File path substring to disambiguate same-name functions. `/` and `\` are interchangeable. |
| `--line <N>` | A line inside the function of interest. |
| `--depth <N>` | Maximum BFS depth (default 3). |
| `--show-lambdas` | Inspect the complete graph, including lambda intermediates. |
| `--direction` | `down` = callees (default), `up` = callers. |
| `--format` | Output format: `text` (default), `json`, `graphviz`, or `mermaid`. |
| `--callgraph-filter <FILE>` | JSON file listing regex patterns over function names; edges whose caller and callee both fail to match are hidden, nodes left without any surviving edge are pruned. The start function (the root) is always kept even when it does not match, so the query anchor stays visible. |

The start function is chosen among definitions whose `[line_start, line_end]`
contains `--line`. Edges are labeled with their resolution (`direct`,
`indirect`, `external`, `ambiguous`) and call-site locations; repeated
callees print `(see above; also file:line)`.

Downward callgraphs also show call sites without a resolved target as
`unresolved` leaves labeled by their callee expression. These retain the call's
source position and count separately from functions; they do not assert a
callee identity. They are available from existing databases that retained the
unresolved sites, without re-analysis.

Re-analyze existing databases to apply the C++
[chained-call position](docs/ANALYSIS.md#call-source-locations) and
[enclosing-scope lookup](docs/CXX.md#c-support-first-step) fixes. These
preserve repeated methods in a chain and recover implicit calls whose class
header is unavailable.

**Examples**

```bash
trace inspect /tmp/hdf.db callgraph --file devsvc_manager.c --line 120 --depth 2
trace inspect /tmp/hdf.db callgraph --file hdf_service_record.c --line 20 --direction up
trace inspect /tmp/hdf.db callgraph --file allocator.c --line 44 --callgraph-filter mem.json
```

### `trace inspect callchain`

New v9 databases count a path such as
`ScheduleAbilityTransaction → lambda → HandleAbilityTransaction` as one
visible hop by default:

```bash
trace inspect graph.db callchain --from ScheduleAbilityTransaction --to HandleAbilityTransaction --depth 1
```

Use `--show-lambdas` to inspect the complete graph. Both callchain and
callgraph support it in either direction and every output format. The
existing public tables and views keep their master column layouts and expose
the lambda-free graph; `raw_*` relations retain the complete analysis.
Lambda-owned variables and flow ownership move to the enclosing non-lambda
function. See the [projection contract](docs/SQLITE_SCHEMA.md#lambda-free-call-graph-views)
for provenance, execution contexts, and raw merging. Existing v7/v8 databases
retain their stored graph; re-export or re-merge to obtain the lambda-free
public interface.

Find all simple call paths (chains) between two functions no longer than `--depth`.

```text
trace inspect <DB> callchain [--from FN|FILE:LINE] [--to FN|FILE:LINE] [--depth N] [--limit N]
```

| Option | Description |
|--------|-------------|
| `--from <FN>` | Start function name, C++ qualified suffix, or `FILE:LINE` (e.g. `main` or `main.c:10`). |
| `--to <FN>` | Target function name, C++ qualified suffix, or `FILE:LINE` (e.g. `target` or `worker.c:25`). |
| `--from-file <SUBSTR>`, `--from-line <N>` | File and line locating the start function. |
| `--to-file <SUBSTR>`, `--to-line <N>` | File and line locating the target function. |
| `--depth <N>` | Maximum path length in call hops (default 5). |
| `--show-lambdas` | Inspect the complete graph, including lambda intermediates. |
| `--direction` | `down` = callers -> callees (default), `up` = callees -> callers. |
| `--limit <N>` | Maximum number of chains to return (default 100, 0 for unlimited). |
| `--format` | Output format: `text` (default), `json`, `graphviz`, or `mermaid`. |
| `--callgraph-filter` | Path to JSON filter config file (`{"functions": ["regex", ...]}`). |

**Examples**

```bash
trace inspect /tmp/trace.db callchain --from main --to target --depth 3
trace inspect /tmp/trace.db callchain --from main.c:10 --to target.c:20
trace inspect /tmp/trace.db callchain --from caller --to helper --format mermaid
```

### `trace inspect sequence`

A bounded call sequence rebuilt from the call-order graphs a
`trace analyze --sequencing` database records: one function body (every
configuration variant side by side), the part of a body reachable from one
call, or the blocks on paths between two calls together with their relation
(`sequenced_before`, `guaranteed_before`, `may_precede`, `may_follow`,
`may_both`, `exclusive`, `unordered` or `unknown`, with the conditions each
claims). Callees are inlined up to `--depth`, each call returning to the
event that made it; loops stay back edges. Unknown callees, bodies without a
graph (dependency, declaration only), recursion, thread and task starts and
IPC bridges are shown as boundaries, and a budget that cuts something leaves a
`truncated` marker. A database analysed without `--sequencing` is rejected
with an error naming the flag. Semantics and limits:
[Call sequencing](docs/USAGE.md#call-sequencing-control-flow-sidecar).

```text
trace inspect <DB> sequence (--function FN | --file SUBSTR --line N [--col C] [--callee NAME])
    [--to-file SUBSTR --to-line N [--to-col C] [--to-callee NAME]]
    [--depth N] [--max-events N] [--max-frames N] [--max-targets N] [--inline-contexts]
    [--format text|json|graphviz|mermaid]
```

| Option | Description |
|--------|-------------|
| `--function <FN>` | Function name, C++ qualified suffix, or `FILE:LINE`; `--file` narrows a name, and shows only the bodies compiled from or written in that file (`/` and `\` are interchangeable). |
| `--file <SUBSTR>`, `--line <N>` | Position of the starting call: its spelling or its macro invocation. A call several configuration variants compile is one call, followed in each of them. |
| `--col <C>`, `--callee <NAME>` | Pick one call when the line holds several (`NAME` or a `::NAME` suffix). |
| `--to-file`, `--to-line`, `--to-col`, `--to-callee` | The second call: show the paths between the two and report their relation. |
| `--depth <N>` | Call levels inlined below the starting function (default 1). |
| `--max-events <N>` | Events shown across all inlined bodies (default 200). |
| `--max-frames <N>` | Function graphs shown, the starting ones included (default 32). |
| `--max-targets <N>` | Targets of one call considered for inlining (default 4). |
| `--inline-contexts` | Also inline the callbacks thread and task starts run; they stay unordered against the starter. |
| `--format` | `text` (default), `json`, `graphviz` or `mermaid`. |

In the text view, calls whose order the language leaves unspecified are
grouped as `{ g(), h() }  (order unspecified)`; `↺` marks a back edge or a
recursive call, `??` an unknown callee and `—` an omitted body.

**Examples**

```bash
trace analyze tests/fixtures/call_sequence --sequencing -o /tmp/seq.db
trace inspect /tmp/seq.db sequence --function for_loop
trace inspect /tmp/seq.db sequence --file branches.c --line 10 \
    --to-file branches.c --to-line 12        # relation: exclusive
trace inspect /tmp/seq.db sequence --function args --format mermaid
```

### `trace inspect diagnostics`

Read diagnostics saved during analysis without rerunning it or writing SQL.
Both minimal and full exports include these records. When diagnostics exist,
`analyze` prints their count and the command to inspect them.

```bash
trace inspect /tmp/trace.db diagnostics
trace inspect /tmp/trace.db diagnostics --stage preprocess --severity warning
trace inspect /tmp/trace.db diagnostics --file main.cpp --format json
```

Text output includes severity, pipeline stage, message, and the original source
path and line when available. `--stage` and `--severity` match exactly;
`--file` matches a literal path substring; `/` and `\` are interchangeable, and
on Windows an absolute existing spelling is canonicalized (8.3 short names
expand to the stored long path). Filters combine, and records retain
export order. Diagnostics for the whole run (such as a solver budget limit)
have no source path and are omitted when filtering by file. JSON output is an
array of objects with `severity`, `file` (nullable), `line`, `message`, and
`stage`; no matches produce `[]` (text: `No matching diagnostics.`).

Some existing parse, IDL, and build-metadata diagnostics store their source
path only inside the message. Use `--stage` to find these: `--file` matches
the structured source path and therefore excludes them. See the
[corpus evaluation and root-cause investigation](docs/EVAL_REPORT.md#inspect-diagnostics--2026-10-14).

### `trace inspect dataflow`

Show possible value flows from a source variable declaration, grouped by
canonical function and global/file scope.

```text
trace inspect <DB> dataflow --file SUBSTR --line N --col C [--depth N] [--direction down|up]
```

| Option | Description |
|--------|-------------|
| `--file <SUBSTR>` | File path substring; `/` and `\` are interchangeable. |
| `--line <N>`, `--col <C>` | Position near a source variable **declaration**. Synthetic intermediates are excluded. |
| `--depth <N>` | Maximum visible transitions after collapsing technical nodes (default 3). |
| `--direction` | `down` = where values flow (default), `up` = where they come from. |
| `--format` | `text` (default), `json`, `graphviz`, or `mermaid`. |

All formats retain numeric identities and omit call-site IDs.
Text function headers list parameter positions, names, types, and variable IDs.
Argument edges qualify cross-function parameters as `dispatch::payload` and
identify the callee in `pass argument [fn#29, argument 2]`. Operations
identify assignments, argument positions, returns, field access, pointer reads
and writes, and indirect calls. Macro calls emphasize the invocation; text and
diagrams retain the macro-body spelling. Text uses fixed indentation; diagrams group by scope.
All formats use the same source-level graph. Text shows every transition selected
by `--depth` and lists every possible callee once per call occurrence. Inspection
loads the requested visible neighborhood and its supporting metadata on demand. Field
labels identify abstract storage paths; call targets appear in separate lists.

These are context-insensitive possible flows. Separate call sites identify
argument-to-parameter wiring; they do not represent separate executions or
preserve correlations between argument pairs. Existing default-argument facts
are not supplemented: omitted defaults currently can have no parameter flow,
while explicit C++ `nullptr` arguments appear as null pointer values without
points-to targets. Each query shows only the graph reachable from its selected
variable: use a receiver downstream or its formal upstream to inspect receiver
passing, and a nullable formal upstream to inspect null arguments. See the
authoritative
[Source-level dataflow presentation](docs/USAGE.md#source-level-dataflow-presentation)
for identity, traversal, provenance, and compatibility rules. The walk stays on
the constraint edges; the memory edges that join a store to the loads of the
same cell are followed by `trace inspect slice`.

Dataflow JSON contains `title`, `direction` (`down` or `up`), `depth`,
`truncated`, `scopes`, `nodes`, and `edges`. The four scope description arrays
(`functions`, `globals`, `statics`, `values`) are always present, unique, and
sorted by numeric ID. Nodes and edges use typed scope references or `null` for
unknown ownership. Every possible callee has a function description.
Each operation has `kind`, `expression`, and `location`, plus its own `callee_id`
when known. Null callee IDs are omitted; edges omit `callee_id` entirely. Argument operations include
their original zero-based `arg_index`; null indices are omitted. Collapsed edges
preserve their distinct recorded operations and callees. This changes the JSON contract:
internal fields and the edge-level argument index are omitted. See
[Source-level dataflow presentation](docs/USAGE.md#source-level-dataflow-presentation)
for field definitions, reference rules, and compatibility.

A dataflow edge in `--format json`:

```json
{
  "from": 701,
  "to": 702,
  "scope": { "kind": "function", "id": 31 },
  "expression": "dispatch(message)",
  "location": { "path": "/project/main.cpp", "line": 38, "col": 5 },
  "operations": [
    {
      "kind": "pass argument",
      "expression": "dispatch(message)",
      "location": { "path": "/project/main.cpp", "line": 38, "col": 5 },
      "callee_id": 32,
      "arg_index": 0
    }
  ]
}
```

**Examples**

```bash
trace inspect /tmp/hdf.db dataflow --file can_test.c --line 33 --col 31
trace inspect /tmp/hdf.db dataflow --file usb_raw_io.c --line 331 --col 23 --depth 4
```

### `trace inspect slice`

A bounded value slice from a variable or field access: up to where the
value comes from, then down to where it goes. Each node lists the
[execution contexts](docs/MODELS.md#execution-contexts) that reach it,
and edges where the value may change hands between threads, tasks or IPC
requests are flagged as cross-context. A flag is a hint, not a proven race.
Rules, output fields and limits:
[Value slice](docs/USAGE.md#value-slice-inspect-slice).

```text
trace inspect <DB> slice --file SUBSTR --line N --col C [--name IDENT]
    [--up-depth N] [--down-depth N] [--format text|json]
```

| Option | Description |
|--------|-------------|
| `--file <SUBSTR>`, `--line <N>`, `--col <C>` | Position of a variable (declaration, use, or a call's argument: `p` in `sink(p);`) or of a field access (`cb_` in `cb_ = cb;`; `p` after `->` in `s->p = p;`, the other `p` being the variable). `--file` is a literal substring of the recorded path (`%` and `_` are not wildcards; `/` and `\` are interchangeable; on Windows an absolute existing spelling is canonicalized). The column is inside the identifier. |
| `--name <IDENT>` | The identifier at the position, when the recorded source file cannot be read from here or the line moves several values. |
| `--up-depth <N>` | Follow up to this many edges backwards to the sources (default 6). |
| `--down-depth <N>` | Follow up to this many edges forwards from each source (default 6). |
| `--format` | `text` (default, for people) or `json` (for tools). |

**Examples**

```bash
trace analyze tests/fixtures/value_slice -o /tmp/slice.db
# `callback_` in `ICallback *cb = callback_;`: written by an IPC handler, read by a thread
trace inspect /tmp/slice.db slice --file value_slice/main.cpp --line 59 --col 25
trace inspect /tmp/slice.db slice --file value_slice/main.cpp --line 59 --col 25 --format json
```

### Graph output formats

Both `callgraph` and `dataflow` accept `--format text|json|graphviz|mermaid`
(`text` is the default). `text` is the indented view shown above; the other
formats emit machine-readable graphs of the same traversal — same nodes,
same edges, same depth limit and truncation semantics. Dataflow text shows
every transition and every possible callee in the graph selected by `--depth`.
`trace inspect dataflow`
prints its candidate/fallback `note:` hints on stderr in every format.

All examples below run the same query on `/tmp/hpp.db`
(`tests/fixtures/hpp_designated_dispatch`):

```bash
trace inspect /tmp/hpp.db callgraph --file hpp_designated_dispatch/launch.cpp --line 5 --depth 3
```

**`--format text`** (default)

```text
callgraph from launch (launch.cpp:5-5) (callees, depth 3):
* launch (launch.cpp:5)
  -indirect-> DispatchToMessage (target.cpp:1) (launch.cpp:5)
2 functions, 1 edges
```

**`--format json`** — a single JSON document with `title`, `direction`,
`depth`, `truncated`, `summary`, `nodes`, and `edges`:

```json
{
  "title": "callgraph from launch (launch.cpp:5-5) (callees, depth 3):",
  "direction": "callees",
  "depth": 3,
  "truncated": false,
  "summary": "2 functions, 1 edges",
  "nodes": [
    {
      "id": 0,
      "depth": 0,
      "label": "launch (launch.cpp:5)",
      "detail": "launch.cpp:5"
    },
    {
      "id": 1,
      "depth": 1,
      "label": "DispatchToMessage (target.cpp:1)",
      "detail": "target.cpp:1"
    }
  ],
  "edges": [
    {
      "from": 0,
      "to": 1,
      "label": "indirect",
      "site": "launch.cpp:5"
    }
  ]
}
```

**`--format graphviz`** — a DOT `digraph` renderable with `dot`:

```bash
trace inspect /tmp/hpp.db callgraph --file hpp_designated_dispatch/launch.cpp --line 5 --depth 3 --format graphviz > call.dot
dot -Tsvg call.dot -o call.svg
```

```dot
digraph "callgraph from launch (launch.cpp:5-5) (callees, depth 3):" {
  rankdir="TB";
  node [shape=box];
  n0 [label="launch (launch.cpp:5)"];
  n1 [label="DispatchToMessage (target.cpp:1)"];
  n0 -> n1 [label="indirect (launch.cpp:5)"];
}
```

**`--format mermaid`** — a Mermaid `flowchart` for GitHub/Markdown or
`mmdc`:

````markdown
```mermaid
flowchart TD
  %% callgraph from launch (launch.cpp:5-5) (callees, depth 3):
  n0["launch (launch.cpp:5)"]
  n1["DispatchToMessage (target.cpp:1)"]
  n0 -->|"indirect (launch.cpp:5)"| n1
```
````

The same flag applies to `dataflow`:

```text
trace inspect /tmp/hpp.db dataflow --file hpp_designated_dispatch/launch.cpp --line 5 --col 12 --format mermaid
```

Every format escapes special characters (quote/backslash for DOT, HTML
entities for Mermaid, JSON via `serde_json`), so arbitrary C++ names and
file paths stay valid input.

## Conditional coverage and GN define evidence

```bash
cargo run -p trace-cli --release --example conditional_coverage -- /path/to/project > coverage.tsv
```

The reporting example records conditional branches and scans `BUILD.gn`,
`*.gni` and `*.gn` for direct string entries in `defines = [...]` and `defines += [...]`.
`GN_DEFINE` TSV rows retain the macro name, whether a value was supplied, the
value, file, entry line, confidence, and enclosing GN conditions. No inferred
define is applied. See [GN evidence](docs/GN_DEFINES.md) for ranking and limits;
`scripts/gen_conditional_coverage_report.py` renders these candidates in a local
report; see [conditional coverage reporting](docs/CONDITIONAL_COVERAGE.md).
