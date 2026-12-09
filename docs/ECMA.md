# JavaScript, TypeScript and ArkTS analysis

Trace indexes ECMA modules and builds a static call graph over the functions it can identify. ECMA analysis has its own SQLite schema. A mixed run produces separate C/C++ and ECMA graphs, plus a catalog that identifies the two snapshots.

## Run it

```sh
trace analyze ./project --languages ecma -o js.db
trace analyze ./project --languages ecma --ecma-api-root ./sdk/api -o js.db
trace analyze ./project --languages cxx,ecma --bundle ./analysis
trace analyze ./project --ecma-all --bundle ./linked
```

- `ecma` selects all three dialects. The aliases `js`, `ts`, and `arkts` select the same frontend. Use a directory to resolve local imports between its files. A single source file limits project discovery to that file.
- `--ecma-all` selects C/C++ and ECMA and enables all implemented cross-language bridge passes, currently ANI and NAPI. Supply `--bundle DIR` for the output. If you also specify `--languages`, include both frontends.
- `--ecma-api-root DIR` adds an indexed source directory and a lookup root for bare imports. Repeat the flag for multiple roots. The project root is searched first, followed by explicit roots in argument order and known OpenHarmony API directories inside the project.
- `--require-local-inputs` checks canonical ECMA sources and API roots against the target directory in both standalone and mixed runs. For a single source file, its parent directory sets the boundary.
- `--solve-budget-pops` and `--solve-budget-secs` apply to each selected solver. A budget-limited result is partial. The CLI reports this and the database records it in `analysis_run.options_json` and `diagnostics`.
- `--full-export` and `--debug-points-to` apply to the C/C++ database in a mixed run. `trace inspect`, the LSP server and `trace-merge` currently read the C/C++ schema. Use SQLite for ECMA queries.

List the graph with one row per call target and the original spelling of the call.

```sql
SELECT p.path, s.line, s.col, src.qualified_name AS caller,
       s.callee_text, dst.qualified_name AS callee, e.resolution
FROM call_edges e
JOIN call_sites s ON s.id = e.call_site_id
JOIN files p ON p.id = s.file_id
JOIN functions src ON src.id = e.caller_fn_id
JOIN functions dst ON dst.id = e.callee_fn_id
ORDER BY p.path, s.line, s.col, dst.symbol_key;
```

For unresolved indirect sites, query `call_sites` with a left join to `call_edges`. Absence of an edge means the analysis found no target for that occurrence.

## Design

```text
discover sources
  ? parse and collect module declarations
  ? register functions and resolve imports / re-exports
  ? lower module initializers, function bodies and closures
  ? propagate callable values and build the call graph
  ? write the ECMA database
```

`trace-ecma::build_program` returns `EcmaOutput` containing a common `trace_ir::Program` and language-specific `EcmaFacts`. The frontend depends on the IR and parsing/discovery support. It stores module identity, declaration kinds, and native status in `EcmaFacts`.

The CLI builds a `trace-pipeline::PipelineConfig` for each run. Its ECMA branch sets the indexing and solver options and runs the shared Andersen solver with an empty function-model set and C/C++ IPC disabled. Calls select registered functions by ID or use a value variable whose points-to set carries callable targets. See [pipeline configuration](LANGUAGE_EXTENSIONS.md#pipeline-configuration).

### Callable value propagation

The index can emit direct calls before solving. Callbacks, callable imports,
and calls through assignments or return values require propagation to a
fixpoint. ECMA lowers function references, copies, and direct and indirect
call-result flow into the shared IR. It marks untyped value cells as capable
of holding function references so the shared solver keeps argument-to-formal
copies active as targets arrive. In particular, a callback returned by one
function can reach another function's parameter and resolve a call there.

The ECMA subset can also be solved by a worklist that propagates function IDs
between value cells and adds argument and return flow as calls resolve. The
current pipeline shares the Andersen worklist and its budget reporting. See
the [indexed and solved graph comparison](EVAL_REPORT.md#ecma-solver-check).

### Parsing and discovery

The pinned `tree-sitter-arkts` 0.3.0 grammar parses `.js`, `.ts`, and `.ets`. Discovery includes declaration files such as `.d.ts`. It skips package installations, generated build directories, VCS metadata and editor output below each discovery root. A directory selected as the project root or an explicit API root is always visited. Module IDs are assigned in sorted discovery order, with project sources before additional API roots.

Invalid UTF-8 is decoded with replacement characters and reported at the first affected line. Other files in the same run are still analyzed.

ArkTS recovery first parses the original file. If the tree contains errors, it can identify `native` declaration tokens in function and method modifier positions and replace them with spaces before reparsing. The byte width stays the same and the collector retains the modifier ranges, including when a comment separates `native` from the declaration. Ordinary identifiers, property accesses and literal text keep their original spelling. Exported source lines and character columns are one-based. Diagnostics aggregate parser recovery nodes by file and identify the first affected line.

### Imports and exports

Relative imports probe indexed paths, known source extensions, declaration suffixes and directory `index` files, including imports spelled `.` or `..`. Bare imports use indexed API roots. Dotted names such as `@ohos.router` are probed as complete filenames before trying a directory-shaped name. API roots index whatever discovered ECMA files they contain, including bodies in implementation files. This is a file resolver with a bounded set of conventions. Package manifests, TypeScript project configuration, CommonJS and dynamic imports need dedicated resolution rules.

If the exact `.js` path is absent, the resolver probes the corresponding `.ts` and `.d.ts` paths. Module specifiers and string-named bindings use decoded values. A default value expression initializes a separate binding. For an identifier initialized from a known callable in a declaration-only module prefix, the analyzer can capture the function at the default export. In other cases the expression contributes its may-values to the default binding. Module-level identifier aliases and default exports preserve known class and namespace identities and instance receiver types regardless of file order. `export { f as default }` retains a live binding to `f`.

Each exported name resolves over explicit definitions, local imported bindings and re-export links. An explicit export takes precedence over star exports. Star exports omit `default`. A cycle is visited once per name lookup. Multiple routes to the same declaration agree. A star export that reaches distinct declarations is omitted and produces a diagnostic. Unresolved calls through imported names can still have an external placeholder target.

Type-only imports and re-exports preserve source and declaration identity. A type-only export can share a name with a runtime star export. A chain of default exports preserves each lookup's class or namespace declaration independently. Annotations prefer lexical class and namespace declarations over type imports. Each export row points to the statement that supplied its binding. Import rows record the decoded specifier, binding kind, type-only modifier, and the resolved module ID when it exists. A resolved module ID identifies the file found for the specifier. A named binding can still fail to resolve within that module.

### Calls and value flow

| Area | Current behavior |
| --- | --- |
| Functions and namespaces | Direct declarations, live imported callable bindings, default export expressions and module or namespace initialization. Merged namespace bodies share exported bindings and keep private variables, functions and classes in their declaring bodies. Members of `declare namespace` and of namespaces in `.d.ts` and `.d.ets` files are visible without an explicit `export`. TypeScript paths with an implementation prefer it over overload signatures. |
| Classes | Explicit instance constructors, instance and static methods, getter return values and callable static fields. Block-local declarations are bound before any bodies in the block are lowered. Class expressions can be constructed directly and carry their class identity into initialized variables. The identity of an imported class expression binding is available before any module body is lowered. A named expression's name is visible inside the class. Superclass expressions, computed keys, static fields and static blocks are evaluated at the declaration or expression. Member lookup uses lexical `this` in arrows and receiver hints from simple annotations or construction. Conflicting receiver hints leave member calls unresolved. |
| Callable values | Local and logical assignments, writable JavaScript function bindings, captures, zero-based positional arguments, explicit returns, expression-bodied arrows and conditional value joins feed flow-insensitive propagation. Switch case declarations share a scope. Named function expressions have a private self-binding. Lexical loop targets shadow outer bindings, and `for...of` can propagate callable array literal elements. |
| External calls | An unresolved named call can have an external placeholder. Unknown indirect values can leave a call site without an edge. |
| ArkUI | The default `UiMode::Methods` indexes component methods and closures found in `build()`. `UiMode::Skip` omits component methods. Builder and modifier calls inside `build()` are outside the graph. |

The graph is best effort. It unions tracked values across assignments and branches. Coverage is limited by the binding and value model, including destructuring, default/rest/spread argument semantics, computed or mutable properties, type narrowing, inherited dispatch, and dynamic rebinding of `this`. An implicit constructor currently contributes no constructor edge. Async functions and `await` can contain ordinary calls. Promise continuation and task scheduling edges require runtime models.

## SQLite snapshots

ECMA schema version 2 includes `files`, `modules`, `imports`, `exports`, `classes`, `interfaces`, `enums`, `type_aliases`, `functions`, `call_sites`, `call_edges`, `diagnostics`, `analysis_run` and `database_identity`. Flow rows are future schema work. Mixed bundles carry cross-language edges in the catalog.

- A function's key uses `ecma:<module_key>#<path>`. Project module keys are root-relative paths with forward slashes. Additional API roots have an ordinal prefix tied to argument order. Repeated declarations at the same path use a source-position suffix. Closures use a source-position suffix and their enclosing function path. Use these keys to join records within a snapshot and to match named functions across runs. Source-position keys can change when declarations move.
- `exports.symbol_key` identifies the resolved declaration. For a function overload path, it identifies the implementation when present. Export coordinates identify the declaration, alias or re-export in the exporting file.
- `call_edges.resolution` distinguishes direct, indirect, ambiguous and external resolution.
- A mixed bundle writes `trace.cxx.db`, `trace.ecma.db` and `trace.meta.db`. An ECMA-only bundle contains the ECMA database and the catalog. The catalog's `databases` table identifies members by relative path, schema version and logical database digest. `symbol_owners` covers ECMA exports, bridge endpoints and other functions marked exported.
- Files are built in private temporary paths. When a bundle directory already contains a catalog, an update must keep the same language databases. Use a different directory to change the language selection. Bundle writers serialize publication, keep backups of the previous language databases, and publish the catalog last. If a replacement fails, the writer rolls back the language files it replaced. If rollback encounters another I/O error, the error gives the location of the retained backups. Readers should compare each opened database identity to the catalog and retry during publication. An interrupted process can require rerunning the export.

## ANI linking demo

The fixture contains an ArkTS call to the native declaration `demo.nativeEcho`.
Its C++ registrar binds that member of `demo` to `Echo`, which then calls
`adjust`. The demo C++ file includes minimal ANI declarations for indexing.

```sh
cargo run -p trace-cli -- analyze tests/fixtures/ani_bridge --languages cxx,ecma --bundle target/ani-demo --link-ani
cd target/ani-demo
sqlite3 trace.meta.db
```

In the SQLite shell, attach both graphs and follow the call into C++.

```sql
ATTACH 'trace.ecma.db' AS arkts;
ATTACH 'trace.cxx.db' AS cpp;

SELECT entry.qualified_name AS arkts_caller,
       native.qualified_name AS native_declaration,
       implementation.name AS cpp_implementation,
       helper.name AS cpp_callee,
       s.line AS registration_line
FROM language_bridges b
JOIN arkts.functions native ON native.id = b.caller_fn_id
JOIN arkts.call_edges incoming ON incoming.callee_fn_id = native.id
JOIN arkts.functions entry ON entry.id = incoming.caller_fn_id
JOIN cpp.raw_functions implementation ON implementation.id = b.callee_fn_id
JOIN cpp.raw_call_edges outgoing ON outgoing.caller_fn_id = implementation.id
JOIN cpp.raw_functions helper ON helper.id = outgoing.callee_fn_id
JOIN bridge_sites s ON s.bridge_id = b.id
WHERE b.kind = 'ani';
```

The fixture returns `demo.run | demo.nativeEcho | Echo | adjust | 34`.
The catalog records the language database IDs, their database-local function
IDs, the stable symbol keys and each registration's original source position.
The bridge has resolution `language_bridge` and the synthetic call-site ID
`4294967295`. Consumers can join the endpoint IDs inside the identified
snapshots. The two standalone call graphs and their solvers retain their
existing language-local format.

### Initial matching rules

- `--link-ani` opts a mixed run into the ANI pass in `PipelineConfig`. The
  pass considers indexed `Namespace_BindNativeFunctions`,
  `Class_BindNativeMethods` and `Class_BindStaticNativeMethods` calls. It
  looks for the preceding `FindNamespace` or `FindClass` on the same
  receiver and handle in that function. The owner can be a literal or an
  indexed same-file `constexpr` string initializer.
- The binder must pass one local initializer table through its `data()`
  and `size()` methods. A second declaration of the table or handle
  prevents a match. The pass rejects reference aliases, later writes and
  address-taking, including a second owner lookup that passes the same
  handle by address. Before the binder, a call on the table leaves the
  registration unresolved. Passing the table to a function or constructor
  also prevents a match unless the index confirms a by-value argument of
  the same type with a trivial copy. The check requires complete layouts
  and verifies recursively that by-value members can be copied trivially.
  Entries use `ani_native_function` with a literal member name, a literal
  signature or `nullptr`, and a named C++ implementation. The C/C++ index
  supplies the preprocessed tokens and their original source positions for
  the registrar's translation unit. ANI resolves the expanded implementation
  spelling in its registration scope and link target. Binder macros use
  the indexed expansion site, and table entries keep their source position.
  A variable that shadows the implementation at the entry or a conflicting
  source variant leaves the bridge unresolved.
- ArkTS matching uses the owner and member name, the namespace or class
  category and the static/instance category. The owner can be a qualified
  ArkTS scope or a scope prefixed with its module filename or dotted
  module path. A unique native declaration and a unique C++ implementation
  are required. The signature is kept as provenance. ABI and overload
  matching are later work.
- Catalog schema version 3 adds `language_bridges`, `bridge_sites` and
  `bridge_diagnostics`. The catalog records selected passes in
  `analysis_run.options_json.bridge_passes`. Competing registrations or ambiguous endpoints
  recorded by the pass leave the edge unresolved. Macro-generated tables,
  computed owners, indirect table arguments, and native-to-ArkTS calls
  require additional evidence and handling.

## NAPI linking demo

Use `--link-napi` with a mixed bundle. It can run alongside `--link-ani`.

```sh
cargo run -p trace-cli -- analyze tests/fixtures/napi_bridge --languages cxx,ecma --bundle target/napi-demo --link-napi
cd target/napi-demo
sqlite3 trace.meta.db
```

```sql
ATTACH 'trace.ecma.db' AS ecma;
ATTACH 'trace.cxx.db' AS cpp;

SELECT DISTINCT entry.qualified_name AS ecma_caller,
       endpoint.qualified_name AS ecma_endpoint,
       native.name AS cpp_definition,
       s.owner AS napi_module,
       s.line AS descriptor_line
FROM language_bridges b
JOIN ecma.functions endpoint ON endpoint.id = b.caller_fn_id
JOIN ecma.call_edges incoming ON incoming.callee_fn_id = endpoint.id
JOIN ecma.functions entry ON entry.id = incoming.caller_fn_id
JOIN cpp.raw_functions native ON native.id = b.callee_fn_id
JOIN bridge_sites s ON s.bridge_id = b.id
WHERE b.kind = 'napi'
ORDER BY ecma_endpoint;
```

The example links `run` through both `@ohos.trace_demo#default.echo` and
`@ohos.trace_demo#echo` to `demo::Echo`. Its literal loader calls link through
`@ohos.trace_demo#ping` to `demo::Ping`, whose descriptor is installed by a
helper. `neverPublished` lies beyond the descriptor count passed by the helper.

The ECMA frontend records NAPI member evidence beside the satellite program.
The initial pass uses these forms:

- Unresolved named imports and static property calls on default or namespace
  imports from `@ohos.<name>`. The registration uses the literal `<name>`.
  Imports that already resolve to an indexed ECMA definition keep that target.
- `requireNapi("<name>").member()` and static member calls on a local `const`
  initialized directly by that loader. A lexically bound `requireNapi` is an
  ordinary ECMA callable.
- Indexed `napi_module_register(&record)` calls over a file-local `napi_module`
  initializer in the same namespace, including reopened namespace blocks.
  Registration and property API calls must resolve to the global NAPI symbols
  with external linkage. The index can contain the API declarations or their
  definitions. The initializer names the module and its C/C++ initialization
  function. The pass maps positions from configured C++ tokens back to their
  original source, including macro uses.
- `napi_define_properties(env, exports, count, table)` in the initializer or
  in a directly called helper in the same translation unit. The first two
  arguments must forward the indexed parameters. The local descriptor array
  uses an inferred length and literal names with positional or designated
  `method` fields. The pass accepts literal counts and common `sizeof` ratios.
  Macro-generated descriptors require the macro definition in the configured
  C/C++ source.

The catalog records `kind = 'napi'`, the native module in `bridge_sites.owner`,
and the descriptor position. The ECMA endpoint is the language-local external
function used by the caller's existing call edge. Duplicate module registrations
and competing methods leave the target unresolved. A write to a candidate
export in the modeled initializer also prevents a match, including a write
through a copy of the exports object handle. A table whose names or count
cannot be verified can suppress bridges for that module.

## Roadmap

| Order | Work | Acceptance checks |
| --- | --- | --- |
| 1 | Expand the language fixtures and parser coverage. Cover ECMAScript module syntax, ArkTS native/decorator variants, and TypeScript declaration signatures. Add dedicated dialect grammars only where the pinned grammar demonstrably loses syntax. | Pin parse-error counts by dialect on the evaluation corpus. Fixtures check original positions with Unicode, comments, CRLF, and recovery. |
| 2 | Complete module and binding semantics. Add explicit TS project and package resolution, support separate declarations occupying the same type and value name, and represent ambiguous and unresolved bindings in the database. Add literal dynamic imports and CommonJS as separate rules. | Validate against ESM and TypeScript resolver fixtures for cycles, star conflicts, package entry points, aliases, and same-named files in different roots. |
| 3 | Extend the local and object value models. Cover destructured bindings, default/rest arguments, callable object properties, inherited calls, and conservative multiple receiver types after reassignment. | Positive and negative call-target fixtures cover aliasing, shadowing, inheritance and missing type information. The same executions yield identical logical digests. |
| 4 | Add explicit ECMA runtime summaries for event dispatch, promises, timers, OpenHarmony taskpool and ArkUI callbacks. Record registration and invocation sites separately. | Each model states its receiver and argument requirements. Tests distinguish callbacks that run from callbacks that are stored, including unknown schedulers. |
| 5 | Add read-side support for the ECMA schema. Start with source lookup, incoming/outgoing calls and definition navigation. Add flow export once variables, sites and arguments can be joined through documented keys. | Run inspect and LSP against standalone and mixed snapshots. Budget-limited and unresolved states remain visible to readers. |
| 6 | Extend ANI owner tracking across helpers and add signature-aware overload selection. Extend NAPI linking to registration across translation units, `napi_create_function` with property assignment, and class methods. Add registered native-to-ECMA callbacks. | Use fixtures with matching and conflicting registrations, absent declarations, duplicate module names and callbacks. Preserve provenance on both sides and report ambiguity. Keep cross-language links in the bundle catalog. |

Callbacks add a separate invocation record. See [Language extensions](LANGUAGE_EXTENSIONS.md).

## Validation

Run the frontend and CLI fixtures locally, then compare the pinned corpus against the checked-in expectations.

```sh
cargo test -p trace-ecma -p trace-pipeline
cargo test -p trace-cli --test it ecma_cases
python scripts/fetch_corpora.py --base target/eval-corpora arkts
python scripts/eval_check.py --corpus-base target/eval-corpora --outdir target/eval-ecma arkts
```

The evaluation checks module/declaration totals and selected call edges. Keep coverage measurements and count changes in [the evaluation report](EVAL_REPORT.md#arkts-satellite-evaluation).
