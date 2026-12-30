# JavaScript, TypeScript and ArkTS analysis

Trace indexes ECMA modules and builds a static call graph over the functions it can identify. ECMA analysis has its own SQLite schema. A mixed run produces separate C/C++ and ECMA graphs, plus a catalog that identifies the two snapshots.

## Run it

For ArkTS projects with native code, start with `--ecma-all --bundle DIR`
and use `--canonical-system-headers` for the native side of the initial
bare-tree run. Choose a compiler that matches the target. Use
`--languages arkts` or `--languages ecma` for a standalone ECMA graph.
[Canonical mode](CANONICAL_SYSTEM_PRELUDE.md)

```sh
trace analyze ./project --ecma-all --canonical-system-headers --bundle ./linked
trace analyze ./project/main.ets --languages arkts -o arkts.db
trace analyze ./project --languages ecma -o js.db
trace analyze ./project --languages ecma --ecma-api-root ./sdk/api -o js.db
trace analyze ./project --languages cxx,ecma --bundle ./analysis
```

- `ecma` selects all three dialects. The aliases `js`, `ts`, and `arkts` select the same frontend. Use a directory to resolve local imports between its files. A single source file limits project discovery to that file.
- `--ecma-all` selects C/C++ and ECMA and enables all implemented cross-language bridge passes, currently ANI and NAPI. Supply `--bundle DIR` for the output. If you also specify `--languages`, include both frontends.
- `--ecma-api-root DIR` adds an indexed source directory and a lookup root for bare imports. Repeat the flag for multiple roots. The project root is searched first, followed by explicit roots in argument order and known OpenHarmony API directories inside the project.
- `--require-local-inputs` checks canonical ECMA sources and API roots against the target directory in both standalone and mixed runs. For a single source file, its parent directory sets the boundary.
- `--solve-budget-pops` and `--solve-budget-secs` apply to each selected solver. A budget-limited result is partial. The CLI reports this and the database records it in `analysis_run.options_json` and `diagnostics`.
- `--full-export` and `--debug-points-to` apply to the C/C++ database in a mixed run. The LSP server reads C/C++ snapshots. Pass the bundle catalog to `trace inspect callgraph` for a traversal across language graphs.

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
  → parse and collect module declarations
  → register functions and resolve imports / re-exports
  → lower module initializers, function bodies and closures
  → resolve modeled module receivers and ETS descriptors
  → propagate callable values and build the call graph
  → write the ECMA database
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

The pinned `tree-sitter-arkts` 0.3.0 grammar parses `.js`, `.ts`, `.ets`, and `.ats`. Discovery includes `.d.ts`, `.d.ets`, and `.d.ats` declarations. It skips package installations, generated build directories, VCS metadata and editor output below each discovery root. A directory selected as the project root or an explicit API root is always visited. Module IDs are assigned in sorted discovery order, with project sources before additional API roots.

Invalid UTF-8 is decoded with replacement characters and reported at the first affected line. Other files in the same run are still analyzed.

The lowerer walks unary chains, left-associative binary chains, nested call receivers, and `else if` chains without consuming stack for each syntax node in the chain. Long callee expressions use a source-relative range and a short suffix to avoid storing every growing prefix in a chain. Other recursive statement and expression lowering has a depth limit. When a module reaches the limit, Trace reports the first affected source line and continues outside the omitted subtree.

ArkTS discovery records a leading `package` header and masks it with offset-preserving whitespace for parsing. The package supplies ANI owner identity. Source paths identify individual modules and relative imports. If the initial tree contains errors, it can identify `native` declaration tokens in function and method modifier positions and replace them with spaces before reparsing. The byte width stays the same and the collector retains the modifier ranges, including when a comment separates `native` from the declaration. Ordinary identifiers, property accesses and literal text keep their original spelling. Exported source lines and character columns are one-based. Diagnostics aggregate parser recovery nodes by file and identify the first affected line. Syntax trees are dropped after declaration collection. The receiver preparation pass
reparses each module with top-level class expressions once. Module initializers
then run across all modules before registered bodies are lowered. Each pass
holds the syntax tree of only the module it is visiting.

Per-file reading, UTF-8 decoding, parsing, declaration collection and line indexing run concurrently on up to the configured worker count (`EcmaOptions::jobs`, filled from the pipeline's jobs; a direct zero setting is serial). Results are assembled in sorted discovery order before file and module IDs are assigned, so module identity, declarations and diagnostics stay deterministic. Lowering remains ordered.

### Imports and exports

Relative imports probe indexed paths, known source extensions, declaration suffixes and directory `index` files, including imports spelled `.` or `..`. Extensionless probes try
`.ets`, `.ats`, `.ts`, `.js`, `.d.ets`, `.d.ats`, then `.d.ts` in each set of candidates. Bare imports use indexed API roots. Dotted names such as `@ohos.router` are probed as complete filenames before trying a directory-shaped name. API roots index whatever discovered ECMA files they contain, including bodies in implementation files. This is a file resolver with a bounded set of conventions. Package manifests, TypeScript project configuration, CommonJS and dynamic imports need dedicated resolution rules.

If the exact `.js` path is absent, the resolver probes the corresponding `.ts` and `.d.ts` paths. Module specifiers and string-named bindings use decoded values. A default value expression initializes a separate binding. For an identifier initialized from a known callable in a declaration-only module prefix, the analyzer can capture the function at the default export. In other cases the expression contributes its may-values to the default binding. Module-level identifier aliases and default exports preserve known class and namespace identities and instance receiver types regardless of file order. `export { f as default }` retains a live binding to `f`.

Each exported name resolves over explicit definitions, local imported bindings and re-export links. An explicit export takes precedence over star exports. Star exports omit `default`. A cycle is visited once per name lookup. Multiple routes to the same declaration agree. A star export that reaches distinct declarations is omitted and produces a diagnostic. Unresolved calls through imported names can still have an external placeholder target.

Type-only imports and re-exports preserve source and declaration identity. A type-only export can share a name with a runtime star export. A chain of default exports preserves each lookup's class or namespace declaration independently. Annotations prefer lexical class and namespace declarations over type imports. Each export row points to the statement that supplied its binding. Import rows record the decoded specifier, binding kind, type-only modifier, and the resolved module ID when it exists. A resolved module ID identifies the file found for the specifier. A named binding can still fail to resolve within that module.

### Calls and value flow

| Area | Current behavior |
| --- | --- |
| Functions and namespaces | Direct declarations, live imported callable bindings, default export expressions and module or namespace initialization. Merged namespace bodies share exported bindings and keep private variables, functions and classes in their declaring bodies. Members of `declare namespace` and of namespaces in `.d.ts`, `.d.ets` and `.d.ats` files are visible without an explicit `export`. TypeScript paths with an implementation prefer it over overload signatures. |
| Classes | Explicit instance constructors, instance and static methods, getter return values and callable static fields. Block-local declarations are bound before any bodies in the block are lowered. Class expressions can be constructed directly and carry their class identity into initialized variables. The identity of an imported class expression binding is available before any module body is lowered. A named expression's name is visible inside the class. Superclass expressions, computed keys, static fields and static blocks are evaluated at the declaration or expression. Member lookup uses lexical `this` in arrows and receiver hints from simple annotations or construction. Conflicting receiver hints leave member calls unresolved. |
| Callable values | Local and logical assignments, writable JavaScript function bindings, captures, zero-based positional arguments, explicit returns, expression-bodied arrows and conditional value joins feed flow-insensitive propagation. Switch case declarations share a scope. Named function expressions have a private self-binding. Lexical loop targets shadow outer bindings, and `for...of` can propagate callable array literal elements. |
| External calls | An unresolved named call can have an external placeholder. Unknown indirect values can leave a call site without an edge. |
| ArkUI | The default `UiMode::Methods` indexes component methods, field initializers and closures found in `build()`. Field initializer calls are attributed to the module initializer in the absence of a modeled component construction. `UiMode::Skip` omits component methods and initializers. Builder and modifier calls inside `build()` are outside the graph. |

The graph is best effort. It unions tracked values across assignments and branches. Coverage is limited by the binding and value model, including destructuring, default/rest/spread argument semantics, computed or mutable properties, type narrowing, inherited dispatch, and dynamic rebinding of `this`. An implicit constructor currently contributes no constructor edge. Async functions and `await` can contain ordinary calls. Promise continuation and task scheduling edges require runtime models.

## SQLite snapshots

ECMA schema version 2 includes `files`, `modules`, `imports`, `exports`, `classes`, `interfaces`, `enums`, `type_aliases`, `functions`, `call_sites`, `call_edges`, `diagnostics`, `analysis_run` and `database_identity`. Flow rows are future schema work. Mixed bundles carry cross-language edges in the catalog.

- A function's key uses `ecma:<module_key>#<path>`. Project module keys are root-relative paths with forward slashes. Additional API roots have an ordinal prefix tied to argument order. Repeated declarations at the same path use a source-position suffix. Closures use a source-position suffix and their enclosing function path. Use these keys to join records within a snapshot and to match named functions across runs. Source-position keys can change when declarations move.
- `exports.symbol_key` identifies the resolved declaration. For a function overload path, it identifies the implementation when present. Export coordinates identify the declaration, alias or re-export in the exporting file.
- `call_edges.resolution` distinguishes direct, indirect, ambiguous and external resolution.
- A mixed bundle writes `trace.cxx.db`, `trace.ecma.db` and `trace.meta.db`. An ECMA-only bundle contains the ECMA database and the catalog. The catalog's `databases` table identifies members by relative path, schema version and logical database digest. `symbol_owners` covers ECMA exports, bridge endpoints and other functions marked exported.
- Files are built in private temporary paths. When a bundle directory already contains a catalog, an update must keep the same language databases. Use a different directory to change the language selection. Bundle writers serialize publication, keep backups of the previous language databases, and publish the catalog last. If a replacement fails, the writer rolls back the language files it replaced. If rollback encounters another I/O error, the error gives the location of the retained backups. Do not replace a bundle while a reader is inspecting it; readers compare each opened database identity to the catalog and fail on a mismatch. Rerun the query after publication finishes. An interrupted process can require rerunning the export.

## Link independent snapshots

Emit endpoint evidence while indexing each language, then run the same matcher
used by a mixed analysis.

```sh
trace analyze ./native --emit-bridge-facts -o native.db
trace analyze ./managed --languages ecma --emit-bridge-facts -o managed.db
trace merge --cxx native.db --ecma managed.db --bundle ./linked
```

The flag adds a versioned `bridge_facts` payload inside each standalone
snapshot and records native endpoint keys in C/C++ snapshots. Re-analyze
inputs that lack the required evidence.
Pass `--cxx`, `--ecma` and `--bundle` together. The linker runs ANI and NAPI,
then uses the evidence and snapshot identities to publish copies of the two
language databases and the regular catalog. Use `-v` for bridge diagnostics. The graph can be relinked
with the source trees unavailable. The linker checks each bridge ID and key
against its owning snapshot. Choose a bundle directory whose output paths
are separate from both input files. See [SQLite schema](SQLITE_SCHEMA.md#runtime-bridge-evidence).

## ANI linking demo

The fixture contains an ArkTS call to the native declaration `demo.nativeEcho`.
Its C++ registrar binds that member of `demo` to `Echo`, which then calls
`adjust`. The demo C++ file includes minimal ANI declarations for indexing.

```sh
cargo run -p trace-cli -- analyze tests/fixtures/ani_bridge --languages cxx,ecma --bundle target/ani-demo --link-ani
cargo run -p trace-cli -- inspect target/ani-demo/trace.meta.db callgraph --file demo.ets --line 5
```

The graph follows `run → nativeEcho → Echo → adjust`. The `ani` edge shows
the registration position. Inspect `native.cpp` at line 22 with
`--direction up` to follow the same graph back to `run`. `callgraph` works
with mixed source bundles and bundles produced by `trace merge`.
Keep both member databases with the catalog.

To query the same path in SQLite, open the catalog from its directory.

```sh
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
  pass considers indexed `Module_BindNativeFunctions`, `Namespace_BindNativeFunctions`,
  `Class_BindNativeMethods` and `Class_BindStaticNativeMethods` calls. It
  looks for the corresponding preceding `FindModule`, `FindNamespace`, or `FindClass` on the same
  receiver and handle. The owner may be a literal, an indexed `constexpr`
  string in the TU or a consistently configured included header, or a local
  pointer initialized from a literal with no intervening uses or mutations.
  This includes pointers deduced with `auto`. A configured TU or a
  consistently configured header can also supply an immutable character array
  initialized from a literal. The TU admits file-static
  string pointers when the source and index show no writes or address escape,
  including escapes through an indexed reference return. Indexed writes use
  the variable's identity. Source checks recognize shadowing through reference and
  parenthesized declarators as well as ordinary member assignments. Qualified
  writes use indexed bindings from the enclosing namespaces outward. Reference
  defaults, constructor member initializers and aggregate elements can also
  expose the pointer. Passing a file-static owner pointer to a call counts
  as an escape unless every indexed target proves that the argument is
  passed by value. Indirect calls and calls with unavailable parameter
  evidence leave the owner unresolved.
  The owner literal is tied to the indexed declaration's full source position.
  A qualified owner argument must agree with the indexed binding.
  For lookups in header macros, the invocation site determines whether
  the owner is local to the invoking file.
- A namespace lookup also admits one bounded descriptor-built form:
  a local `Namespace` value initialized from
  `arkts::ani_signature::Builder::BuildNamespace("literal")`, a local string
  value initialized from that object's `Descriptor()`, and
  `descriptor.c_str()` passed as the lookup's first argument. The builder and
  descriptor calls must resolve directly at their original source positions to
  unique, non-synthetic declarations with the expected builder and descriptor
  types; the indexed builder result, descriptor value, `c_str()` temporary and
  lookup argument must carry the same local variables. Each declaration or
  configured definition must be backed by consistent configured source
  variants. The locals must be single declarations; apart from the namespace
  object's `Descriptor()` receiver and the string's `c_str()` argument, neither
  may be used, reassigned, addressed or escaped before the lookup. A shadowed
  lookalike builder or conflicting configured builder or owner definitions
  leaves the owner unresolved. An unresolved descriptor form also leaves the
  binder call unresolved, reporting `unsupported ANI registration at
  FILE:LINE:COL (Namespace_BindNativeFunctions)`; conflicting configured
  source variants report `no unique configured ANI registration source for
  PATH`. Each table entry resolves independently, so an unresolved signature on
  one entry does not suppress its ordinary siblings.
- The normal path uses a lookup in the binder function. Two bounded helper
  forms are also supported within one translation unit. A direct helper
  may receive the environment and handle as parameters. Every observed
  direct caller must be in the binder's translation unit, resolve uniquely, and
  supply the same owner through a stable local handle. A single-argument helper
  can also look up a literal owner with the supplied environment and return the handle
  unchanged in one return statement. The binder must initialize its local
  handle from that call. The native index establishes call identity and the
  source view verifies the arguments. Lookups are matched within their indexed
  caller, so copies in different link targets do not compete. When the same
  binder is indexed in a GN source set and its owning shared library, the
  library copy supplies the registration. A wrapper such as
  `CheckBindStatus(env->Class_BindNativeMethods(...))` consumes the result.
- The binder passes a table through `data()` and `size()`. It can be local
  or a preceding `const` or `constexpr` initializer in the same file scope. A second declaration of the table or handle
  prevents a match. The pass rejects reference aliases, later writes and
  address-taking, including a second owner lookup that passes the same
  handle by address. Before the binder, a call on the table leaves the
  registration unresolved. Passing the table to a function or constructor
  also prevents a match unless the index confirms a by-value argument of
  the same type with a trivial copy. The check requires complete layouts
  and verifies recursively that by-value members can be copied trivially.
  The initializer can use `std::array {...}`. Entries use
  `ani_native_function` with a literal member name, a literal signature
  (including adjacent C++ strings) or `nullptr`, and a named C++ implementation.
  A signature may also name a preceding file-scope `const` or `constexpr`
  character array with a literal initializer, a stable local `std::string`
  initialized from a literal or adjacent C++ strings and passed through
  `c_str()`, or a local `std::string` initialized by
  `BuildSignatureDescriptor()` on a stable default-constructed
  `arkts::ani_signature::SignatureBuilder` that earlier receives only a fluent
  chain of literal `Add*` and `SetReturn*` method calls. The builder declaration
  or configured definition must be source-backed across observed variants. The
  unqualified name must occur
  only at its declaration and in ANI signature slots in the configured TU.
  The C/C++ index
  supplies the preprocessed tokens and their original source positions for
  the registrar's translation unit. ANI resolves the expanded implementation
  spelling in the lexical scope of the table initializer within the binder's
  link target. When distinct TUs define the same native signature and no
  image scope separates them, the registrar's own strong definition takes
  precedence. This does not select between different C++ overloads. For a
  file-scope table the indexed `data()` receiver must point
  to that declaration. Binder macros use
  the indexed expansion site, and table entries keep their source position.
  A variable that shadows the implementation at the entry or a conflicting
  source variant leaves the bridge unresolved. A template-id can point to the
  unique indexed function template body. An entry with a known member name
  and an unsupported signature or implementation produces its own diagnostic.
  It does not suppress entries for other members.
- The OpenHarmony `Exports` registry adapter follows parameterless,
  constructor-attributed `GetInstance()->AddMethod` producers through the
  shared registry and the `ani_native_function` vector to
  `Class_BindNativeMethods`. It recognizes the
  module-to-class initializer map and the converter tests' fixed class lookup.
  Registration enumerates all module keys and fails if any produced module
  lacks a nonempty class name in the map. The fixed lookup consumes only
  its selected module.
  Module keys, member names, and class owners can use adjacent C++ string
  literals.
  Both the literal registration arguments and the binder's data path must be
  visible in configured C++ source. Producers must be in the binder's link
  target, or under its source directory in a bare-tree analysis. Its indexed
  `GetInstance` and `AddMethod` calls must reach the validated registry
  definitions. The adapter checks that the `AddMethod` definition takes
  `module`, `name`, and `impl` in that order before interpreting producer
  arguments. The constructor prefix through registration must match the
  supported environment setup and lookup statements. Accesses to
  `implementations_` outside the validated registry methods leave the registry
  unresolved. `GetMethods` must return a const lvalue reference, and the
  adapter checks configured field users in scope even when they do not call
  the singleton getter. It checks every configured variant for field use,
  ignoring declarations and accesses to a separate class's own field.
  For out-of-line methods, the qualified owner resolved in the enclosing
  namespace must have that field in its indexed layout before the adapter
  ignores an implicit or explicit `this` access.
  Indexed users of the getter require configured
  source evidence. Each producer
  is indexed by its initializer and expansion position, including macro calls
  that register several members at one location. The registration site is the
  producer's expansion position. An indexed call that can reach `AddMethod`
  without a verified producer leaves its module and member unresolved. If the
  call has no recoverable key, that registry's matches stay unresolved. Other
  registry implementations need their own evidence path.
- ArkTS matching uses the owner, member name and binding kind. Module
  registrations select top-level functions. A declared package qualifies
  a class or namespace owner and its filename- and path-qualified forms.
  Module owners use the file stem or relative module path under the package.
  The module path excludes the full source or declaration suffix, including
  `.d.ets` and `.d.ats`. Runtime descriptor lookup uses the same path.
  Without a package, the matcher recognizes the same source forms directly.
  A nearby `arktsconfig.json` can add an owner qualified by its
  `compilerOptions.package` and `rootDir`. The equivalent CMake
  `arktsconfig.in.json` works when `rootDir` is equal to or below
  `${CMAKE_CURRENT_SOURCE_DIR}`. Source package declarations take precedence.
  An ANI namespace owner ending in `.ETSGLOBAL` can address the corresponding
  module's top-level native declarations.
  ANI `<ctor>` entries match ArkTS native constructors. A unique native
  declaration and a unique C++ implementation are required. When there are
  several ArkTS declarations for one member, a structurally valid descriptor
  can select a unique declaration by parameter count. Fixed arrays must contain
  exactly one element type. Same-arity overloads still require
  type matching. The signature is kept as provenance.
- Catalog schema version 3 adds `language_bridges`, `bridge_sites` and
  `bridge_diagnostics`. The catalog records selected passes in
  `analysis_run.options_json.bridge_passes`. Competing registrations or ambiguous endpoints
  recorded by the pass leave the edge unresolved. Recognized unsupported
  registration sites and absent managed declarations also produce diagnostics.
  Macro-generated tables,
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
- Literal `requireNapi("demo")`, `requireNapiPreview("demo.so", false)`
  and `require("./demo.node")` loads. Preview accepts a single literal or
  an additional boolean. Preview strips the shared-object suffix and
  conventional library prefix. Node uses the basename without `.node`.
  Both filename forms preserve hyphens in the module name.
  The Node model accepts unescaped absolute paths and explicit relative paths
  starting with `./` or `../`. Bare requests such as `pkg/demo.node` stay
  ordinary calls because they require Node's package lookup to identify a file.
  Lexically shadowed loaders stay ordinary calls. A tracked write to a runtime
  loader anywhere in the indexed ECMA program blocks its use as native evidence,
  including writes in default parameters of functions and closures, even in
  a different module. Writes can use an
  unshadowed identifier, `globalThis`, or a tracked copy of the global object.
  Unshadowed `globalThis` reads share one receiver identity across modules.
  The straight-line
  `globalThis` slot model accepts a single assignment before use in the same
  function and rejects competing writes, including writes through tracked copies
  of `globalThis`. A call or construction between the
  assignment and the receiver read can replace the slot, so the read uses
  ordinary resolution. A valid read can also be assigned to a local alias,
  and writes through that alias invalidate the affected export. The proof
  also stops at suspension and loop boundaries.
  Nested functions contribute effects through call barriers. Their computed
  names are evaluated in the enclosing scope and can write a slot directly.
  The slot write and call index is built once per body on the first candidate
  slot assignment. Both forms of loading use the
  loader-write facts collected during normal lowering, including from modules
  without literal loads. A write to an unknown `globalThis` property can affect
  every loader. Unmodeled receiver writes can block member matches in their
  own file. Whole-project loader invalidation uses writes to the global object
  or receiver provenance that can reach it. The mutation check follows values
  stored on a receiver, including `globalThis` stored by an object or array
  literal or a later assignment. A member store follows receiver copies,
  possible helper arguments and tracked member projections. Both stores and
  write invalidation follow the requested property through tracked object
  spreads and skip mismatched known property names. A projection is uncertain
  when it has no known value or an unmodeled call received its base as an
  argument or receiver. For a projection without a known value, the check
  considers global escapes in the same file. For shared objects it matches
  each opaque call or constructor with its own arguments and receiver.
  If an argument can reach the global object, the check follows the receiver,
  other arguments and values within object and array literals passed to that
  call. It follows their aliases and dependent property reads across modules.
  Replacing `box.inner` can therefore make a write through `box.inner.g` a
  possible loader replacement.
  In programs with inheritance, the check also considers stores on implicit
  receivers and class objects, static fields and getter returns.
  The escape check shares reachability across files and
  considers only writes to loader names, tracked slots or unknown keys. Compound
  assignments and updates use the receiver evaluated for the member read or recover
  its indexed class or namespace identity. If depth-limited lowering
  omits any subtree, Trace withholds loader-derived bridge evidence across the
  project and retains ordinary call lowering and explicit import evidence. The
  same fallback applies when receiver provenance propagation exhausts its work
  budget. Property comparisons count toward that budget. A store through an
  unknown spread can supply its value to any matching property projection.
- For local loads the frontend defers member calls on value bindings in candidate
  files until their bodies are lowered. It follows copies, indexed actual
  arguments and returned variables within a file containing a load. The pass
  follows direct callees and single-source copies of an unchanged function
  address. A method or getter can supply actuals and returns after the receiver
  is traced to the declaring class or its static object. Instance dispatch
  requires a direct indexed construction with no unmodeled base or explicit
  constructor return value. The proof for `this` uses indexed receiver
  bindings and proven value copies. A recursive call on the same `this`
  leaves that receiver evidence unchanged. The mutation check also follows possible
  aliases through actual arguments and returned values, including awaited
  async results. Async functions and generators cannot supply positive
  loader provenance to their call results.
  Receiver annotations alone do not prove ordinary dispatch. A resolved call
  from another file invalidates the callee's
  parameter proof. Calls through reassigned or ambiguous callable bindings
  invalidate parameter proofs for their indexed possible targets. Passing,
  returning, or using an indexed function in a default initializer invalidates
  its parameter and receiver proofs because it can be invoked elsewhere. Calling
  a detached method also invalidates its receiver proof. TypeScript's explicit `this` parameter
  consumes no actual argument. Rest parameters bind arrays. Writes through
  their elements can affect any corresponding actual, including across modules.
  The rest arrays are excluded from positive loader provenance. Reassignments,
  including destructuring and `for…of` or `for…in` patterns that reuse a `var`
  binding, block propagation. Compound writes, updates, missing arguments and unknown
  alternatives also block it. Writes through a constructor's `this` or a copy
  of it can invalidate method dispatch on the constructed value.
  Destructuring defaults and computed keys are evaluated for their effects.
  Default values and arguments with positions made uncertain by a spread can
  contribute mutation aliases. Positive argument provenance requires a known
  actual position.
  If an unmodeled iterable may supply a parameter, a write through that
  parameter invalidates matching properties on tracked receivers across modules.
  `yield` evaluates its operand and leaves the resumed value unknown.
  Reads of static fields and namespace variables require an unchanged receiver
  that resolves to the declaring object. Replacing a member of an enclosing
  namespace also invalidates its nested class or namespace. Static initializers
  bind `this` to their class object. For static method dispatch through `this`,
  the frontend checks possible base classes through copies and indexed calls.
  A proven loader binding supplies the NAPI endpoint even when it has a receiver
  annotation. An explicit write to the named export on that receiver or a
  tracked copy leaves the call to ordinary member resolution. Writes with an
  unknown property name invalidate all native member matches for that object.
  Node loads share these writes across repeated loads of the same resolved
  filename. Relative paths resolve from the importing file's directory, so
  addons with the same basename in different directories remain distinct.
  If a written receiver is unmodeled, the frontend conservatively blocks
  matching properties in that source file. It also traces nested receivers
  through possible object-literal contents, copies, and arguments of indexed
  calls across modules. These paths provide write evidence. Positive loader and
  return provenance stays limited to the same-file calls described above.
- Indexed `napi_module_register(&record)` calls over a file-local `napi_module`
  initializer in the same namespace, including reopened namespace blocks.
  Registration and property API calls must resolve to the global NAPI symbols
  with external linkage. A bare property API call lacking a bound callee
  can use the native graph's translation-unit resolver. The call must have
  no callable variable and exactly one matching global target. This covers
  declarations in a different translation unit when Node headers are absent.
  Call sites are matched within a link target. When GN identifies a unique
  shared library consuming a source set, registration uses the shared library
  copy if it is available. The initializer names the module and its C/C++
  initialization function. The pass maps positions from configured C++ tokens
  back to their original source, including macro uses.
- `napi_define_properties(env, exports, count, table)` in the initializer or
  in a directly called helper in the same translation unit. The first two
  arguments must forward the indexed parameters. The local descriptor array
  uses an inferred length and literal names with positional or designated
  `method` fields. The pass accepts literal counts and common `sizeof` ratios.
  Macro-generated descriptors require the macro definition in the configured
  C/C++ source. A local `const std::array` can supply the list through its
  `size()` and `data()` methods.
- A configured Node-style `napi_register_module_v1` C ABI export can
  forward its two parameters to a native initializer in the same translation
  unit. The configured shared-library or `.node` output supplies the loader
  name. A GN hint requires direct source membership or a source set with a
  proven unique owning library. Synthetic GN paths cannot supply a loader name
  through their suffix. When the output supplies a name, an unsupported
  initializer still counts as a competing registration for that name.

The catalog records `kind = 'napi'`, the native module in `bridge_sites.owner`,
and the descriptor position. The ECMA endpoint is the language-local external
function used by the caller's existing call edge. Duplicate module registrations
and competing methods leave the target unresolved. A write to a candidate
export in the modeled initializer also prevents a match, including a write
through a local or file-scope copy of the exports object handle. A table whose
names or count cannot be verified can suppress bridges for that module.

### ETS runtime calls

`ets_interop_js_napi` has a small, explicit ECMA model. A recognized loader
and literal descriptors are required. The following example uses both supported forms.

```js
let vm = requireNapiPreview('ets_interop_js_napi.so', false);
const run = vm.getFunction('Ldemo/ETSGLOBAL;', 'work');
run();
const Worker = vm.getClass('Ldemo/Worker;');
Worker.start();
```

The existing per-module function index accepts a declared package or its
file-qualified form, such as `std.core.Intl` for `Intl.ats` in package
`std.core`. For files without a package, it accepts the file stem or the
root-relative path without the extension. It looks up `work` or
`Worker.start` relative to that module. A unique defined top-level function becomes
an ordinary callable through `AddrOfFn`. A class descriptor can resolve a
static method call. Getter reads use ordinary property resolution. Multiple
definitions, constructed descriptors, instance
dispatch and a receiver of unknown origin remain unsupported. The JS call to
the loader member can have a NAPI registration in the catalog. The call to
`work` or `Worker.start` belongs to the ECMA graph and retains its own site.
The model requires no runtime implementation or ABI simulation.

### Bridge coverage

Mixed `analyze` and `merge` report the same `BridgeCoverage` counters. The
first counts are observed binder calls or Node entry points, followed by
accepted ANI tables or nonempty NAPI descriptor sets. Resolved entries have
a C++ target. A descriptor containing a value instead of a method can
contribute an unresolved entry. Both the total and matched endpoint counts
use distinct managed function IDs. Matched registration sites
count emitted endpoint and registration pairs. One endpoint can have many
callers. These counts describe supported evidence and cannot establish recall.
Older snapshots can omit the binder or table counts.

To inspect use sites, open `trace.meta.db` in the bundle directory and run

```sql
ATTACH 'trace.ecma.db' AS ecma;
SELECT b.kind, b.caller_symbol_key, count(DISTINCT e.call_site_id) AS uses
FROM language_bridges b
LEFT JOIN ecma.call_edges e ON e.callee_fn_id = b.caller_fn_id
GROUP BY b.kind, b.caller_symbol_key;
```

## Missing Node headers

### Automatic C++ registration recovery

`trace analyze` selects the `node-module-v1` model for `--ecma-all`,
mixed runs with `--link-napi`, and native `--emit-bridge-facts` exports.
Ordinary C/C++ analysis and ANI-only runs use the project's definitions.
The model applies after normal lookup of an active `#include <node_api.h>`
or `#include "node_api.h"` fails. A resolved header takes precedence, even
if one of its own dependencies is missing. The rule also respects existing
definitions, later `#undef` and project redefinitions.
[Preprocessor behavior](PREPROCESSOR.md#missing-header-macros)

The model expands `NAPI_MODULE(name, init)` to the C-linkage entry point
`napi_register_module_v1` forwarding `env` and `exports` to `init`.
External C-linkage entries remain eligible when defined inside a C++ namespace.
Both macro arguments must contain tokens other than whitespace. Wrong arity
or a blank argument produces a diagnostic at the outermost invocation. The
model supplies only that macro. SDK declarations, version
constants, C source files and OpenHarmony `napi/native_api.h` are outside
its scope. The native extractor applies its usual forwarding and descriptor
checks. The output library supplies the loader name because the first
macro argument can be a placeholder. When command records are absent, the
existing GN reader can provide a [shared-library hint](ANALYSIS.md#link-targets-and-weak-symbols).
An inferred module gets its own catalog diagnostic. A missing or competing
image remains unresolved. Reading system headers or installing Node is
unnecessary for this check.

The native `diagnostics` table keeps the original missing include and
records each modeled invocation with its source position. The invocation
diagnostic travels through `bridge_facts` to `bridge_diagnostics` in offline
runs and appears directly in mixed bundles. It identifies the model and
invocation even when the extractor cannot establish a bridge. `bridge_sites`
records the original descriptor position for each matched export.
[Runtime Core checks](EVAL_REPORT.md#missing-node-header-experiment)

### Diagnose a missing edge

For a Node-style registration check three pieces of evidence in order.

1. Inspect the native snapshot for missing includes and the exported
   initializer. Look for `node-module-v1` to identify fallback use. Rebuild
   older native snapshots from source to capture this evidence.
2. Check for an inferred module diagnostic or an existing output image.
   An unscoped GN observation can supply a name even when `target_id` is
   null. If neither exists, inspect the shared-library target and dependencies.
   Canonical preprocessing cannot supply library ownership.
3. Check that the ECMA loader name and member match the library and an
   exported descriptor. Compare `bridge_sites` and `bridge_diagnostics` in
   the catalog. After correcting native inputs, regenerate the native
   snapshot with `--emit-bridge-facts` and relink it with the saved ECMA
   snapshot. [Snapshot workflow](#link-independent-snapshots)

```sql
-- Run on the native analysis snapshot.
SELECT message FROM diagnostics WHERE message LIKE '%node_api.h%';
SELECT f.name, t.output
FROM raw_functions AS f LEFT JOIN link_targets AS t ON t.id = f.target_id
WHERE f.name = 'napi_register_module_v1';
```

## Roadmap

| Order | Work | Acceptance checks |
| --- | --- | --- |
| 1 | Expand the language fixtures and parser coverage. Cover ECMAScript module syntax, ArkTS native/decorator variants, and TypeScript declaration signatures. Add dedicated dialect grammars only where the pinned grammar demonstrably loses syntax. | Pin parse-error counts by dialect on the evaluation corpus. Fixtures check original positions with Unicode, comments, CRLF, and recovery. |
| 2 | Complete module and binding semantics. Add explicit TS project and package resolution, support separate declarations occupying the same type and value name, and represent ambiguous and unresolved bindings in the database. Add literal dynamic imports and CommonJS as separate rules. | Validate against ESM and TypeScript resolver fixtures for cycles, star conflicts, package entry points, aliases, and same-named files in different roots. |
| 3 | Extend the local and object value models. Cover destructured bindings, default/rest arguments, callable object properties, inherited calls, and conservative multiple receiver types after reassignment. | Positive and negative call-target fixtures cover aliasing, shadowing, inheritance and missing type information. The same executions yield identical logical digests. |
| 4 | Add explicit ECMA runtime summaries for event dispatch, promises, timers, OpenHarmony taskpool and ArkUI callbacks. Record registration and invocation sites separately. | Each model states its receiver and argument requirements. Tests distinguish callbacks that run from callbacks that are stored, including unknown schedulers. |
| 5 | Add read-side support for the ECMA schema. Start with source lookup, incoming/outgoing calls and definition navigation. Add flow export once variables, sites and arguments can be joined through documented keys. | Run inspect and LSP against standalone and mixed snapshots. Budget-limited and unresolved states remain visible to readers. |
| 6 | Extend ANI beyond single-hop helpers only for measured gaps and add signature-aware overload selection. Extend NAPI linking to registration across translation units, `napi_create_function` with property assignment, and class methods. Add registered native-to-ECMA callbacks. | Use fixtures with matching and conflicting registrations, absent declarations, duplicate module names and callbacks. Preserve provenance on both sides and report ambiguity. Keep cross-language links in the bundle catalog. |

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
