# System architecture

Trace indexes source into an in-memory program, solves the call graph and pointer flows, and publishes SQLite snapshots. C/C++ is the default frontend. JavaScript, TypeScript and ArkTS use the optional ECMA frontend.

| Crate | Responsibility |
| --- | --- |
| `trace-ir` | Common symbols, source spans, types and flow facts. |
| `trace-preproc`, `trace-cxx` | C/C++ preprocessing, translation-unit lowering and per-target merge. |
| `trace-ecma` | ECMA module discovery, parsing, declaration and import resolution, and lowering. |
| `trace-analysis` | Pointer assignment graph, propagation, call edges and function models. |
| `trace-pipeline` | Typed configuration and orchestration for C/C++ and satellite frontends and analyses. |
| `trace-db` | SQLite exporters, language database catalog and C/C++ snapshot queries. |
| `trace-cli` | Command entry point and selection of individual or mixed-language analysis. |
| `trace-capi`, `trace-lsp`, `trace-merge` | C/C++ embedding, editor, and cross-repository snapshot consumers. |

## Analysis and export

```text
 C/C++   preprocess ? parse and lower ? merge ? solve ? C/C++ DB
 ECMA    parse ? resolve modules ? lower ? solve     ? ECMA DB
 Mixed   publish both databases and a catalog of their identities
```

Each frontend owns its discovery, symbol binding and original source positions. The frontend writes common facts to its own `Program`. The ECMA frontend also writes typed module and declaration facts in `EcmaFacts`. Solver configurations are selected per run. ECMA uses the shared propagation engine with C/C++ function models and IPC detection disabled.

The CLI configures its frontend and solver stages through `trace-pipeline`. Mixed exports retain one graph per database. The catalog records their logical identities so a reader can detect mismatches during an update. The optional ANI pass links ArkTS native declarations to registered C++ definitions after analysis and writes synthetic edges to the catalog. See [Language extensions](LANGUAGE_EXTENSIONS.md).

The C/C++ indexing and linking rules are in [Analysis](ANALYSIS.md) and [C/C++ architecture](ARCHITECTURE.md). ECMA syntax, resolution, its schema and the implementation roadmap are in [ECMA analysis](ECMA.md).
