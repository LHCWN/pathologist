# AGENTS.md — Contributor guide for trace

This file is for AI agents and human contributors working on the trace codebase.

## Repository map

| Crate | Purpose |
|-------|---------|
| `trace-ir` | IDs, types, symbol table, flow constraints, program container |
| `trace-preproc` | Custom C/C++ preprocessor (lexer, directives, LineMap, conditionals) |
| `trace-cxx` | File discovery, include graph, tree-sitter C/C++ parse, AST → IR lowering, merge, compile commands |
| `trace-ecma` | ECMA satellite frontend: discovery, `tree-sitter-arkts` parse, module resolution, IR lowering (see [docs/ECMA.md](docs/ECMA.md)) |
| `trace-pipeline` | Typed frontend, solver and snapshot linking plans, including native cross-repository call graph reconstruction |
| `trace-analysis` | PAG construction, Andersen solver, call graph, arg flow, IPC bridges, function summaries |
| `trace-db` | SQLite schema and export (minimal/full/debug) |
| `trace-capi` | C ABI wrapper library (`libtrace_capi`), C header (`crates/trace-capi/include/trace.h`), FFI indexing and inspect API |
| `trace-cli` | CLI entry point (`analyze`, `merge`, `inspect`, reporting examples) |
| `trace-lsp` | Read-only stdio LSP server (`trace-lsp --db`): call hierarchy over an existing analysis database, via `trace-db` editor queries; see [LSP configuration](docs/LSP.md) |

Analysis documentation is split by aspect:

| Document | Covers |
|----------|--------|
| [OPTIONS.md](OPTIONS.md) | Command options and example workflows |
| [docs/SYSTEM_ARCHITECTURE.md](docs/SYSTEM_ARCHITECTURE.md) | Multi-frontend system design: C/C++ core, satellites, trace-pipeline orchestration, late linking, database bundle |
| [docs/PIPELINE_MIGRATION.md](docs/PIPELINE_MIGRATION.md) | Snapshot workflow migration and planned Semantic IR stages |
| [docs/LANGUAGE_EXTENSIONS.md](docs/LANGUAGE_EXTENSIONS.md) | Fixed core/satellite policy, satellite facts, late binding and extension rules |
| [docs/ANALYSIS.md](docs/ANALYSIS.md) | Overall C/C++ design: pipeline, source locations, symbol identity, link targets, merging |
| [docs/IR.md](docs/IR.md) | Type and call-record storage, IR flow constraints, returns, conditions, casts, smart pointers |
| [docs/POINTERS.md](docs/POINTERS.md) | PAG, solver, field/array modeling, argument wiring |
| [docs/CXX.md](docs/CXX.md) | C++ lowering, templates, automatic objects, factories, IDL |
| [docs/ECMA.md](docs/ECMA.md) | JavaScript/TypeScript/ArkTS frontend, grammar/normalization, module resolution, ECMA IR and schema, ANI/NAPI bridge design |
| [docs/MODELS.md](docs/MODELS.md) | Function models, IPC bridges, callbacks, execution contexts |
| [docs/USAGE.md](docs/USAGE.md) | Value slices, sequencing, dependency roots, compilation databases, exploration |
| [FAQ.md](FAQ.md) | Known imprecision, performance notes, recommendations |

## Pipeline (do not reorder casually)

`trace-pipeline` owns source plans and snapshot linking. Keep the frontend
indexes paired with their language facts. Use `PipelineResult.cxx` and
`PipelineResult.ecma` for scheduled analyses. The native PAG belongs to
C/C++ export. See [execution and ownership](docs/SYSTEM_ARCHITECTURE.md#execution-and-ownership).

The C/C++ source branch follows this order.

```
discover .c/.cpp/.h → IncludeGraph → preprocess (cache) → parse/lower per TU (C or C++ grammar) → merge → build PAG → solve → export SQLite
```

- **`.c`** and **`.cpp`/`.cc`/`.cxx`** files are indexed as TUs (grammar per extension); headers enter via `#include` in preprocessed source.
- **`merge_unit_index`** combines per-TU `UnitIndex` into one `Program` (remap ids, deduplicate header entities).
- **`CallReturn`** / **`fn_returns`** expand at PAG build (after merge), not at per-TU lower time.
- **ECMA sources** (`.ets`, `.ats`, `.ts`, `.js`) use a separate frontend: `trace-ecma` discovers modules, parses with `tree-sitter-arkts`, applies offset-preserving `native` normalization, resolves imports/exports, and lowers into a satellite `Program` plus `EcmaFacts` (`EcmaOutput`). The CLI selects frontends and independent analyses through `trace_pipeline::PipelineConfig`. See [docs/ECMA.md](docs/ECMA.md).
- **Snapshot linking** (`trace merge`) runs through `trace_pipeline::SnapshotLink`. Native linking reconstructs cross-repository call graphs. Mixed linking consumes persisted ANI/NAPI evidence. See [system architecture](docs/SYSTEM_ARCHITECTURE.md#snapshot-linking).
- **C API** (`trace-capi`) exposes native analysis stages and queries exported databases via SQLite.

Each stage must remain independently testable.

Ordinary shared-header indexing has substeps inside these phases: warm and
settle preprocessing, settle standalone orphan headers, lower selected header
variants while retiring their consumed expansions, plan reusable preambles,
merge header units (`pch-merge`), then lower/merge orphan headers and source
TUs. See [Shared system header bundles](docs/PREPROCESSOR.md#shared-system-header-bundles)
and [Indexing syntax reuse](docs/CXX.md#indexing-syntax-reuse) before
changing their ordering or cache lifetimes.

## Invariants

1. **LineMap**: Preprocessor must preserve mappable `(original_file, line, col)` for output offsets. All exported spans use **original** file/line/col (resolved via LineMap, cached expansions included). General entities inside macro expansions attribute to the expansion site. Calls spelled in source macro replacement lists instead use the macro-body spelling as their request position and retain the outermost invocation in `CallSite::expansion_span`; semantic scope and ownership use that expansion span (see [Call source locations](docs/ANALYSIS.md#call-source-locations)). Header-origin entities are deduplicated across TUs at merge time.
2. **Soundness**: May-analysis — over-approximate when uncertain (unknown index → array summary; **`FieldSummary`** for fields outside [isolated local callback tables](docs/POINTERS.md#isolated-local-callback-fields)).
3. **Phase boundaries**: Preprocessor must not depend on analysis. IR must not depend on SQLite. Analysis must not depend on SQLite.
4. **IDs**: Use newtype IDs from `trace-ir` (`FnId`, `VarId`, `CallSiteId`, `FieldId`, etc.). Do not use raw integers in public APIs. `SymbolTable::call_sites` must stay sorted by `CallSiteId`: allocation is increasing, append paths push in that order, and the vector is never reordered, because `call_site_by_id` binary-searches it. `SYNTHETIC_CALL_SITE` (`u32::MAX`, IPC bridges) is never stored in the vector.
5. **Internal linkage**: `static` functions are not in `fn_by_name`. A `static` class member is not one: it has external linkage wherever its body is written. Solver and `pag.expand_return_flows` must resolve scope-first, not through external-only `resolve_function` — and through the image-aware forms, `resolve_function_in_scope_in_target` / `resolve_function_candidates_in_target`, passing the caller's target. The unscoped wrappers name no image and are for callers that genuinely have none (lowering, which runs before targets exist).
6. **Storage classes**: file-scope `static` → `FileStatic`; function-local `static` → `FnStatic` (see `storage_for` in `lower.rs`).
7. **IPC detection (see `docs/MODELS.md`, "OpenHarmony IPC bridges")**: Proxy/stub pairs are detected from class-name suffixes (`*Proxy`/`*Client` and `*Stub`, or `*Host` with a dispatcher, declared-class `HandleX` handler, or binder-stub ancestry) + recognized IPC send call presence, or named by an `.idl` interface (`Program::idl_interfaces`; see `docs/CXX.md`, "IDL-generated interfaces"); bridges match by interface + method-name correspondence. Detection is **pure** (reads `&Program`, returns `Vec<IpcBridge>`, no `Program` mutation, no control-flow/opcode analysis) and runs during PAG build; the solver injects a synthetic `CallGraphEdge` per bridge (`call_site_id = SYNTHETIC_CALL_SITE`). Synthetic sites must never be indexed into `Program.symbols.call_sites`. IPC pairing is deliberately **not** link-target scoped: the boundary it models is a process boundary, so proxy and stub normally belong to different link images and a bridge edge may cross `target_id` (see `docs/ANALYSIS.md`, "Link targets and weak symbols").
8. **Dependency roots (`--dep <PATH>`)**: Dependency roots isolate external build dependencies from code under analysis. Sources under dependency roots never become translation units. Headers in dependency roots contribute declarations only: function bodies merge as declarations (`is_defined = false`) without local variables, call sites, flow constraints, or return flows. All symbols from dependency roots are marked `is_dep = true`.
9. **Compilation databases (`--compile-commands`)**: Automatic discovery (`compile_commands.json` at target root or `build/`, or explicit flag). Commands provide per-TU include paths, macros, forced includes (`-include`), and language standards. CLI `--include` precedes compilation database `-I`, and CLI `-D` overrides database macros.
10. **Determinism and bit-reproducibility**: The pipeline must produce identical SQLite analysis data across runs with identical inputs (excluding run metadata such as `analysis_run.created_at`). Preprocessing cache discovery publishes to the expansion cache in unit order whatever the job count (`docs/PREPROCESSOR.md`, "Parallel discovery"), so header content never depends on scheduling. Distinct strong definitions of a C++ function from separate translation units are indexed separately; within a target, a matching strong definition takes precedence over a weak one (see `docs/ANALYSIS.md`, "Link targets and weak symbols"). In translation units defining a function, direct calls resolve exclusively to that unit's definition; units without a definition treat matching definitions as equal candidates. Solver iterations and PAG traversal order must remain deterministic. Propagation order is part of that contract: the solver's reused buffers and filtered source views must be filled in the same order as the per-step vectors they replace (see [Propagation highlights](docs/POINTERS.md#propagation-highlights)).
11. **PAG and Solver monotonic convergence**: The Andersen solver uses worklist-based propagation over PAG constraints. Parameter copy wiring and points-to sets must grow monotonically toward a fixpoint. No flow-sensitive or path-sensitive branching is permitted.
12. **ECMA frontend isolation**: `trace-ecma` depends only on `trace-ir` and its tree-sitter grammar; it must not depend on `trace-cxx`, `trace-analysis`, or `trace-db`. Normalization must preserve byte offsets, and every exported span must use original-file coordinates. ECMA facts live in `trace_ecma::EcmaFacts` beside the satellite `Program` (`EcmaOutput`) and must not add language-specific fields to the C/C++ core. C/C++ analysis must ignore them. ANI/NAPI links use database-scoped endpoints and registration sites in the mixed catalog. Document bridge changes in `docs/ECMA.md`.
13. **Core/satellite and late binding**: C/C++ is the primary program model. Additional languages are optional satellites that emit a common `Program` subset plus typed satellite facts; they must not add language-specific fields to shared core structures. Cross-language work is late-bound through stable symbol keys and bridge records, not through a joint merged `Program` or joint solver. The target contract is fixed in [docs/LANGUAGE_EXTENSIONS.md](docs/LANGUAGE_EXTENSIONS.md).

## IR flow constraints (`trace-ir/src/flow.rs`)

Lowering emits `FlowConstraint` (+ `ReturnFlow` on functions). Document new kinds in `docs/IR.md` before adding.

Current kinds:
- `Copy { dst, src }`: Pointer assignment (`p = q`).
- `AddrOfVar { dst, src }`: Address-of variable (`p = &x`).
- `AddrOfFn { dst, callee }`: Address-of function (`p = handler`).
- `Load { dst, src }`: Load through pointer (`y = *p`).
- `Store { dst, src }`: Store through pointer (`*p = y`, `field = val`).
- `GepField { dst, base, field, field_name }`: Field address or access (`&obj.field`, `p->field`). `field_name` disambiguates structurally distinct types sharing positional field offsets.
- `ContainerElement { dst, owner, element }`: Gives `dst` the address of the owner's typed, index-insensitive element cell. See [Container elements](docs/CXX.md#container-elements).
- `ArrayFnMember { array, callee }`: Function-pointer array initializer member (`{ fn0, fn1 }`).
- `CallReturn { dst, callee_name, caller }`: Direct call assignment (`dst = callee()`), expanded during PAG construction using `fn_returns` in `caller`'s scope (`None` for a file-scope initializer; see `docs/IR.md`, "Return-value flow").
- `CallReturnResolved { dst, callee }`: Return from an exact selected `FnId`, expanded by the PAG; used after merge for file-scope getters without a call site.
- `CallReferenceReturn { dst, callee_name }`: Address returned by a direct file-scope reference getter; expanded after merge in the destination's file and link target using `LvalueAddress` facts.
- `CallReferenceReturnDeclared { dst, callee, args }`: Address returned by a selected file-scope getter; its declaration and explicit actual variables are remapped, matched to definitions by signature in the destination's file and link target, then bound before address-return expansion.
- `CallReturnIndirect { dst, callee_var }`: Indirect/virtual call assignment (`dst = callee_var()`), callee resolved at analysis time from points-to sets.
- `NewHeap { dst }`: Heap allocation (`new T(...)`, and a smart-pointer factory's object; see `docs/CXX.md`, "Factory construction"), allocates fresh heap location so constructor's implicit `this` has concrete pointees.
- `StringConst { dst, value }`: String literal constant interned as abstract location, enabling dynamic symbol lookup (`dlsym`, `GetProcAddress`).
- `NullPointer { dst }`: Explicit C++ `nullptr` value, copied from a PAG value node with no abstract location or points-to targets.
- `UnwrapPointer { dst, src }`: Step through a smart pointer's overloaded `->`/`*` (`sp->field`) or modeled owning-pointer `get()` into a pointee-typed receiver or raw-pointer result; the solver admits only pointee-compatible locations (see `docs/IR.md`, "Smart-pointer unwrap").

Return-value flow (`ReturnFlow` in `program.fn_returns`):
- `AddrOfVar { src }`: `return &var`
- `AddrOfFn { callee }`: `return &fn`
- `Copy { src }`: `return local` or `return param`
- `Call { callee_name, result }`: `return other()` (transitive call return with a temporary for that occurrence's modeled field result)
- `LvalueAddress(inner)`: address/copy/call fact for the original cell of a returned reference; expanded only for address consumers (see `docs/IR.md`, "Return-value flow")

## Adding analysis constraints

1. Document constraint kind in `docs/IR.md`
2. Add IR fact in `trace-ir/src/flow.rs` if needed; lower in `trace-cxx/src/lower.rs`
3. Map to PAG in `trace-analysis/src/pag.rs` (`build_flow_constraints`)
4. Handle in `trace-analysis/src/solver.rs` worklist propagation
5. Add fixture C/C++ file + integration test

## Export / CLI

- Default export is **minimal** (call graph + arg-flow + PAG flow graph; see `trace-db/src/export.rs`).
- `--full-export`: types, all variables, `locations`
- `--debug-points-to`: retain/export points-to and the `locations` it references
- Document schema changes in `docs/SQLITE_SCHEMA.md` and `README.md`

## Adding preprocessor features

1. Document in `docs/PREPROCESSOR.md` first
2. Add lexer tests if new token kinds are needed
3. Add fixture under `tests/fixtures/preproc/` (builtin fallback macros go
   under `tests/fixtures/builtin_macros/`)
4. Update phase table (P0/P1/P2) in docs

## Libc and external summaries

Register external function summaries and function models (`FnModelSet`, loaded via `--models <FILE>`) in `trace-analysis/src/summaries.rs`. Document each summary's imprecision in `docs/MODELS.md`.

## Tests

- Unit tests in each crate (`#[cfg(test)]`)
- Integration fixtures in `tests/fixtures/<name>/`
- Each fixture: `*.c` / `*.cpp` sources + optional `expected.json` metadata
- ECMA frontend fixtures may use `.ets` / `.ats` / `.ts` / `.js` under `tests/fixtures/<name>/` or `tempfile` trees; keep the `tree-sitter-arkts` pin exact and update the grammar-coverage measurements in `docs/ECMA.md` when it changes
- Run: `cargo test --workspace`
- Tests that need a scratch tree or a scratch SQLite file use `tempfile` (`tempfile::tempdir()`, or `common::TempDb` in `trace-cli` integration tests): the directory is removed when the value drops, on a failed assertion too, so no PID-suffixed paths and no manual `remove_dir_all`
- C++ member-call result typing (receiver cv, ref-qualifiers, value categories, casts, lambdas, fields, smart pointers) is checked against a real compiler by `python3 scripts/cpp_overload_diff.py` (needs `clang++` and `target/release/trace`; exits 1 when the exported call edge is a different overload than the compiler picks, `--strict` also when the receiver is left untyped; `--volatile` adds the overload sets that differ in `volatile`, which the analyzer does not model)
- Eval corpora (OpenHarmony trees pinned by revision in `scripts/eval_expected.json`): `python3 scripts/fetch_corpora.py` once, then `python3 scripts/eval_check.py`; re-capture the expectations when a change legitimately moves the counts. Checks read the complete `raw_*` graph by default; `public_*` globals and sites or probes marked `"relations": "public"` read the [lambda-free projection](docs/SQLITE_SCHEMA.md#lambda-free-call-graph-views)
- When changing C++ lowering or cross-TU merge, run the HiView and Camera canonical checks with a debug build to exercise indexing assertions on real inputs. Use the [pinned corpus and compiler setup](docs/EVAL_REPORT.md#pinned-evaluation-profiles-and-master-comparison--2026-11-19).

  ```sh
  cargo build -p trace-cli
  python3 scripts/eval_check.py --bin target/debug/trace --corpus-base target/eval-corpora --outdir target/eval-debug-canonical --expected scripts/eval_expected_canonical.json hiview camera
  ```

  On Windows, pass `--bin target/debug/trace.exe` and use `python` if that is how Python 3 is installed.

## Do not

- Use Clang/gcc as the primary preprocessor (custom preproc is a project requirement)
- Commit `.db` files or `target/`
- Break workspace crate dependency direction (IR has no deps on analysis; analysis has no deps on DB)
- Add flow-sensitive analysis without explicit design approval
- Edit the plan file in `.cursor/plans/`
- Use raw integers for entity IDs in public APIs (use `FnId`, `VarId`, etc.)
- Use non-deterministic container iteration (e.g. iterating raw `HashSet` or unseeded `HashMap` when output order matters)

## Code quality

- Keep one source of truth for symbol identity, link-target ownership, and resolution precedence. Reuse the shared resolver and metadata instead of duplicating policies in lowering, analysis, or export.
- Keep documentation rules in one authoritative section and link to it from summaries, comments, and change descriptions. Update that section when behavior changes; keep measurements in `docs/EVAL_REPORT.md`. For header-function sharing and lookup ownership, use `docs/ANALYSIS.md`, "Shared header functions".
- Keep shared SQL and export behavior in one place across minimal and full modes; extend existing helpers rather than maintaining parallel implementations.
- Preserve simple phase boundaries and explicit invariants. Avoid speculative abstractions and unnecessary scans or allocations in per-symbol and solver hot paths.

## Build commands

```bash
cargo build --workspace
cargo test --workspace
cargo run -p trace-cli --release -- analyze tests/fixtures/direct_call -o /tmp/out.db
```

Use `cargo run -p trace-cli --release -- …` (or rebuild `target/release/trace` after every compile) so benchmarks run the current binary.

## Common tasks

| Task | Where to look |
|------|---------------|
| Editor call hierarchy (LSP) | `crates/trace-lsp/src/`, `crates/trace-db/src/inspect/editor.rs` → [docs/LSP.md](docs/LSP.md) |
| Fix include resolution / graph | `trace-cxx/src/deps.rs`, `trace-preproc/src/preprocessor.rs` |
| Shared system-header bundles / preamble cache / syntax reuse / `TRACE_PROFILE_INDEX` | `trace-preproc/src/preprocessor.rs` (`is_cacheable_header`, `OutputScope`), `trace-cxx/src/lower.rs` (`HeaderIr`, `HeaderExpansionConsumers`), `parse.rs` (`edit_previous`), `index_profile.rs` → [Shared system header bundles](docs/PREPROCESSOR.md#shared-system-header-bundles), [Indexing syntax reuse](docs/CXX.md#indexing-syntax-reuse), [Indexing diagnostics](docs/MEMORY_PROFILE.md#indexing-subphase-timings) |
| Canonical system-header prelude (`--canonical-system-headers`) | `trace-cxx/src/lower.rs` (`canonical_system_preamble`, prelude run and lowering thread, final merge), `trace-preproc/src/preprocessor.rs` (`apply_canonical_prelude`, `canonical_base_key`, covered-include skip in `process_file`), `trace-preproc/src/options.rs` (`CanonicalSystemPrelude`) → [Canonical system-header prelude](docs/CANONICAL_SYSTEM_PRELUDE.md) |
| Analyze-phase cost / points-to propagation | `trace-analysis/src/solver.rs` → [Propagation highlights](docs/POINTERS.md#propagation-highlights) |
| Measure peak memory / phase CPU (Linux: `scripts/profile_memory.py`; macOS: `scripts/profile_memory_macos.py`, compare `phys_footprint`) | `docs/MEMORY_PROFILE.md`, [macOS measurements](docs/PERFORMANCE_REVIEW.md#incremental-per-tu-ir-cache-macos-measurements-and-decision-175) |
| Analyze-phase name lookup order | `trace-ir/src/symbol.rs` → [Shared header functions](docs/ANALYSIS.md#shared-header-functions) |
| Return-value / call assignment flow | `trace-cxx/src/lower.rs`, `pag.expand_return_flows` |
| Variadic parameter packs (`Args &&...args`, `args...`, `std::forward<Args>(args)...`) | `trace-cxx/src/lower.rs` (`lower_parameters`, `collect_call_arg_nodes`, `mark_pack_actuals`), `trace-ir/src/symbol.rs` (`Function::pack_positions`), `program.rs` (`pack_vars`), `merge.rs`, `trace-analysis/src/solver.rs` (`wire_actuals`, `recorded_position`, `invoke_alignments`) → `docs/POINTERS.md` ("Variadic parameter packs") |
| Static / internal call resolution | `symbol.rs` (`resolve_function_in_scope_in_target`), `solver.rs`, `pag.rs` |
| Link targets / weak symbols | `link_commands.rs` (reading build metadata), `target_merge.rs` (per-image scopes and weak selection), `symbol.rs` (`TargetScope`) |
| Fn-ptr arg-flow export | `solver.rs` (`extract_arg_flow`), `export.rs`, `arg_flow_edges.actual_fn_id` |
| Flow-graph export / inspect queries | `export.rs` (`export_flow_graph`), `inspect.rs` |
| Where a flow edge's operation is written (`flow_origins`; enclosing function as the innermost definition holding the line) | `trace-cxx/src/lower.rs`, `flow_origins.rs`, `merge.rs`, `trace-db/src/export.rs` (`export_flow_provenance`), `inspect.rs` (`innermost_definition_holding`) → `docs/POINTERS.md` ("Where a value moves") |
| Field summary / GEP fallback | `trace-analysis/src/pag.rs`, `solver.rs` |
| New SQLite column | `trace-db/src/schema.rs`, `export.rs`, `docs/SQLITE_SCHEMA.md` |
| Parse new C/C++ construct | `trace-cxx/src/lower.rs` |
| C++ spellings the pinned grammar rejects (attributed `friend`, computed `decltype` bases, GNU `__typeof__`, member-function pointers) | `trace-cxx/src/parse.rs` (`normalize_cpp_parse_syntax`, `cpp_type_operand_parses`), `cpp_type_names.rs` → `docs/CXX.md` ("C++ parse-input normalization") |
| Constructor/destructor sites of automatic objects (`T x;`, scope exit, range-for/catch variables) | `trace-cxx/src/lower.rs` (`emit_automatic_lifecycle`, `lifecycle_members`, `lower_statement_local`, `range_element_desc`) → `docs/CXX.md` ("Automatic objects") |
| Constructor sites of factory-built objects (`std::make_shared<T>`, `std::make_unique<T>`, `sptr<T>::MakeSptr`) | `trace-cxx/src/lower.rs` (`factory_constructed_class`, `emit_factory_construction`, `construct_on_heap`, shared with `lower_new_object`) → `docs/CXX.md` ("Factory construction") |
| Member-initializer lists (`Base(a)`, `m_(a)` constructing; `cb_(cb)` storing into a non-class member) | `trace-cxx/src/lower.rs` (`lower_field_initializer_list`, `lower_class_initializer`, `lower_aggregate_subobjects`, `lower_default_member_initializer`, `lower_implicit_copy_subobjects`, `lower_inherited_subobjects`, `initializer_constructors`, `lifecycle_members`, `store_member_initializer`, recursive `lower_class_definitions`), `trace-ir/src/types.rs` (reference fields, constant array bounds, scoped default initializers, own cv/ref constructor signatures and explicit imports preserved by header merges) → `docs/CXX.md` ("C++ support (first step)", constructions) |
| C++ virtual dispatch & hierarchy | `trace-ir/src/program.rs` (`inheritance`), `trace-cxx/src/lower.rs` (`expand_virtual_overrides`) |
| Owning-pointer `get()` aliases, returned wrapper references, and getter definition visibility | `trace-cxx/src/lower.rs` (`pointer_extraction`, `receiver_value`, `settle_merged_pointer_extractions`), `trace-analysis/src/pag.rs` → [Smart-pointer unwrap](docs/IR.md#smart-pointer-unwrap) |
| C++ smart pointer unwrapping | `trace-cxx/src/lower.rs` (`ArrowReturn`), `symbol.rs` |
| Member calls on a class the unit never declares (`MessageParcel &data; data.WriteInt32()`) | `trace-cxx/src/lower.rs` (`undeclared_class_guess`), `trace-ir/src/types.rs` (`note_guessed_class`, `is_guessed_class`), `symbol.rs` (`spelled_alike`, `int_stands_for_fn_ptr`) → `docs/CXX.md` ("Undeclared receiver classes") |
| Smart-pointer value flow (`sp->field`, `wp.lock()`) | `trace-cxx/src/lower.rs` (`decompose_field_path`, `emit_wrapper_boundaries`, `weak_promotion`, `promoted_receiver_value`), `trace-analysis/src/solver.rs` (`unwrap_admits`) → `docs/IR.md` ("Smart-pointer unwrap", "Weak-pointer promotion") |
| C++ class-template member return substitution | `trace-ir/src/program.rs` (`TemplateReturn`), `trace-cxx/src/lower.rs` (`register_template_return`, `substituted_template_return`), `merge.rs` → `docs/CXX.md` |
| Type of a call-expression receiver (`S::Get().Open()`) | `trace-cxx/src/lower.rs` (`CallResult`, `call_result_shape`, `receiver_desc`) → `docs/CXX.md` |
| C API functions / FFI bindings | `crates/trace-capi/src/`, `crates/trace-capi/include/trace.h`, `docs/CAPI.md`, `Doxyfile` |
| Dependency roots (`--dep`) | `trace-cxx/src/configured.rs`, `merge.rs`, `trace-db/src/inspect.rs`, `trace-cli/src/main.rs` |
| OpenHarmony `.idl` synthesis (interfaces/proxies/stubs) | `trace-cxx/src/idl.rs` (`parse`, `Names::of`, `cpp_type`, `render`, `synthesize`), `lower.rs` (`build_program_inner`), `trace-analysis/src/ipc.rs` (`scan`) → `docs/CXX.md` ("IDL-generated interfaces") |
| Measure what the configuration excludes (`#if` arms not taken) | `PreprocessOptions::record_conditionals` + `PreprocessResult::conditionals` (`trace-preproc/src/conditionals.rs`), `trace-cli/examples/conditional_coverage.rs`, `scripts/gen_conditional_coverage_report.py` → `docs/CONDITIONAL_COVERAGE.md` |
| Bounded conditional-variant exploration (`--explore`) | `PreprocessOptions::explore` + `explore_budget`, `trace-cxx/src/explore.rs`, `gn_defines.rs`, `merge_unit_variants`, `lower.rs` → `docs/USAGE.md` |
| Parallel discovery pass (expansion-cache writes) | `trace-cxx/src/expansion_discovery.rs`, `trace-preproc/src/journal.rs` → `docs/PREPROCESSOR.md` |
| Compilation database (`--compile-commands`) | `trace-cxx/src/compile_commands.rs`, `configured.rs`, `merge_unit_variants` → `docs/USAGE.md` |
| Function models / summaries | `trace-analysis/src/summaries.rs` (`FnModelSet`, `--models`) → `docs/MODELS.md` |
| Value slice with execution-context hints (`inspect slice`), memory access edges (`mem_read` / `mem_write`) | `trace-db/src/inspect/slice.rs` (`resolve_slice_start`, `value_slice`, `render_slice`), `trace-analysis/src/memory.rs` (`memory_accesses`), `trace-db/src/export.rs` (`export_flow_graph`, `export_memory_origins`), `trace-cxx/src/lower.rs` (`read_field_receiver`) → `docs/USAGE.md` ("Value slice"), `docs/POINTERS.md` ("Memory access edges") |
| Callbacks a callee runs / thread entry points (`invoke`, `pthread_create`, `std::thread`) | `trace-analysis/src/summaries.rs` (`Effect::Invoke`, `InvokeArgs`), `solver.rs` (`wire_invocations`, `callback_edges`) → `docs/MODELS.md` ("Callback invocation") |
| Call order between calls (`--sequencing`, `cfg_*` tables, `inspect sequence`) | `trace-ir/src/cfg.rs` (`FunctionCfg`, `add_variant`, `compact`, `remap`), `trace-cxx/src/cfg_build.rs` (`CfgRecorder`, `build_function_cfg`), `merge.rs` (`merge_unit`), `trace-db/src/export.rs` (`export_cfg`, `read_cfgs`), `trace-db/src/inspect/sequence.rs` (`sequence_graph`, `render_sequence`), `trace-pipeline/src/native_link/mod.rs` (`site_keys`) → `docs/USAGE.md` ("Call sequencing") |
| Execution contexts (thread/task starts, IPC handlers, multi-instance evidence; `execution_contexts` table) | `trace-analysis/src/contexts.rs`, `summaries.rs` (`ContextKind`), `solver.rs` (`callback_edges`), `trace-cxx/src/lower.rs` (`repeats_in_loop`, `CallSite::in_loop`), `trace-db/src/export.rs`, `trace-pipeline/src/native_link/` → `docs/MODELS.md` ("Execution contexts") |
| OpenHarmony task/thread primitives (`ffrt::submit`, `PostTask`, `ThreadPool`, timers, HDF work), framework entries (`Thread::Run`, `ProcessEvent`, `OnRemoteDied`), qualified model matching, the receiver a task is queued on | `trace-analysis/src/summaries.rs` (`builtin`, `ModelLookup`: `lookup`, `model`, `entry`; `class_may_be`), `contexts.rs` (`framework_entries`), `trace-cxx/src/lower.rs` (`Receiver`, `CallSite::receiver`) → `docs/MODELS.md` ("Model matching", "Built-in models", "Execution contexts") |
| Noise macro filtering (`--ignore-macro`, `--ignore-logging`) | `trace-preproc/src/line_map.rs`, `trace-cxx/src/lower.rs`, `trace-analysis/src/summaries.rs` → `docs/USAGE.md` |
| ECMA source discovery / module resolver | `trace-ecma/src/discover.rs`, `resolve.rs` → [docs/ECMA.md](docs/ECMA.md) |
| ArkTS grammar / `native` normalization | `trace-ecma/src/normalize.rs`, `collect.rs`; pin `tree-sitter-arkts` exactly → [docs/ECMA.md](docs/ECMA.md) |
| ECMA lowering / closure call graph | `trace-ecma/src/lower.rs`, `EcmaOutput`/`EcmaFacts` → [docs/ECMA.md](docs/ECMA.md) |
| ECMA database / bundle export | `trace-db/src/ecma.rs` (`export_ecma_to_sqlite`, `export_bundle`) → [docs/ECMA.md](docs/ECMA.md) |
| Multi-language pipeline / CLI | `crates/trace-pipeline/src/lib.rs`, `trace-cli/src/main.rs` (`--languages`, `--bundle`) → [docs/ECMA.md](docs/ECMA.md) |
| ArkTS eval expectations | `scripts/eval_expected.json` (`arkts` corpus) → [docs/EVAL_REPORT.md](docs/EVAL_REPORT.md) |
| Lightweight bridge verification | `python3 scripts/check_runtime_bridges.py ~/arkcompiler_runtime_core` after a debug CLI build. Use isolated source files and runtime models. See [stage one](docs/PIPELINE_MIGRATION.md#stage-one-acceptance). |
| ANI and NAPI linking | `crates/trace-pipeline/src/ani.rs`, `napi.rs`, `bridge_source.rs`, `trace-db/src/ecma.rs`, [ANI demo](docs/ECMA.md#ani-linking-demo), [NAPI demo](docs/ECMA.md#napi-linking-demo) |
| Builtin fallback macros | `trace-preproc/src/preprocessor.rs`, `tests/fixtures/builtin_macros/` → `docs/PREPROCESSOR.md` |
