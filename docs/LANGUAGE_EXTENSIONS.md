# Language extensions

C/C++ is the primary program and uses the default CLI path. Additional language frontends are optional satellites. Each emits a separate `trace_ir::Program` for common symbols, call sites and flow constraints, plus typed frontend facts outside the core IR. An ECMA run can also stand alone.

## Pipeline boundary

- The configured C/C++ indexer owns discovery, preprocessing, indexing and linking within C/C++ build targets.
- `trace-ecma::build_program` returns an `EcmaOutput` with the ECMA program and `EcmaFacts`. Both can be used without loading C/C++ or SQLite.
- `trace-pipeline` exposes separate native and ECMA analysis handoffs.
  Native export consumes a PAG and its analysis results. ECMA export consumes
  its index and graph result. The handoffs currently adapt the shared solver
  and common `Program` structures.
- `trace-db` writes an individual database or the bundle catalog and language databases. The catalog carries language database identities and the stable keys of ECMA exports. See [ECMA analysis](ECMA.md#sqlite-snapshots).

## Pipeline configuration

Rust callers can choose `PipelineConfig::cxx()`, `ecma()`, or `all()`. The plan holds primary C/C++ options, a list of satellite frontends, and an ordered list of analyses. Each analysis variant owns its language-specific settings. C/C++ accepts the full solver model set and uses its container models during indexing. ECMA accepts worklist budgets and keeps its solver isolated from C/C++ models and IPC discovery.

```rust
use trace_pipeline::{AnalysisSpec, EcmaAnalysisOptions, Pipeline, PipelineConfig};

let config = PipelineConfig::all()
    .with_jobs(4)
    .with_analysis(AnalysisSpec::Ecma(EcmaAnalysisOptions {
        solve_budget_pops: Some(250_000),
        ..Default::default()
    }));
let result = Pipeline::new(config).run(root)?;
```

Frontend and analysis selection are independent. Use `with_ecma_options` to set API roots and ArkUI lowering. Use `with_analysis` to schedule a solver or replace its options. `Pipeline::run` validates the plan before indexing and returns language-owned indexes in `result.programs.cxx` and `result.programs.ecma`. The optional `result.cxx` holds the native PAG and solved graph. The optional `result.ecma` holds the ECMA graph. Index-only branches have an index and an empty analysis slot. Duplicate stages, analyses without their frontend, and requested bridge passes that are still unimplemented produce an error. Tools that need indexed programs alone can call `build_programs`, which applies the selected C/C++ container models during indexing.

The CLI translates `--languages`, indexing flags and solver budgets into the same plan. It uses the staged primary indexing and solver methods so it can report timings and retry C/C++ indexing with newly discovered include roots.

## Late binding

The configured native producer extracts registration facts while it has the
merged index and original positions. ECMA projects managed declarations and
NAPI uses into its own endpoint facts. The matcher receives only the two fact
sets. It emits bridge edges and diagnostics with database-scoped endpoints and
original source positions. A mixed run can pass the facts in memory. The
standalone exporters can persist the same facts for source-independent
linking. See [independent snapshots](ECMA.md#link-independent-snapshots).

Keep each language's model, identity and resolution policy in that language's frontend or analysis entry point. Keep new language-specific payloads outside `Program`, `SymbolTable` and the shared entity types. Extend the pipeline and catalog when adding an implemented frontend or bridge. Mixed runs can enable the native registration passes through `--link-ani` and `--link-napi`. See the [ANI demo](ECMA.md#ani-linking-demo), [NAPI demo](ECMA.md#napi-linking-demo) and [ECMA roadmap](ECMA.md#roadmap).

`SnapshotLink::run` selects the artifact workflow. Its native variant uses C/C++
graph and linking metadata to reconstruct calls across repositories. Its mixed
variant loads the endpoint facts and calls the shared ANI/NAPI matcher.
See the [snapshot linking architecture](SYSTEM_ARCHITECTURE.md#snapshot-linking)
and [migration plan](PIPELINE_MIGRATION.md).
