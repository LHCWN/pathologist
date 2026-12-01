# Static checker design

The checker pass answers questions about the state immediately before an operation, using facts from the current function and its resolved call contexts. It checks whether an evaluated pointer access can receive null and whether a release can consume an object already released. The same program points, pointer values, and model resolution support both checks.

## Pipeline

Run checks after call resolution and before SQLite export. The Andersen solver continues to provide flow-insensitive may-alias information and candidate callees. The checker computes its own state over the CFG. A PAG location can represent multiple runtime objects, and an empty points-to set establishes neither nullness nor absence of an alias. Use candidate alias information to conservatively invalidate state. Base definite pointer identity on evidence in the checker state. [Analysis properties](../ANALYSIS.md#properties) · [Pointer analysis](../POINTERS.md)

```mermaid
flowchart LR
    Lower["Lower typed operations and call sites"] --> Merge["Merge body variants"]
    Merge --> Solve["Build PAG and solve"]
    Merge --> Check["Run enabled checks"]
    Solve --> Check
    Models["Function models"] --> Solve
    Models --> Check
    Solve --> Export["Export SQLite"]
    Check --> Export
```

Keep check graphs and their state opt-in. Use a read-only view of source-level invocation targets and selected alias facts. The first implementation tracks local copies, transfers known identities and exact exposed slots across calls, and invalidates escaped state conservatively. If a later check needs PAG aliases, project the selected facts while solver state is available, keeping that projection independent of debug export. [Invocation targets](INTERPROCEDURAL.md#synchronous-call-candidates) · [Solver result and options](../../crates/trace-analysis/src/solver.rs)

## Operation graph

Extend the node-ownership mechanism in `CfgRecorder` to record operations during lowering and place them using the existing CFG traversal. Use a checker graph in `trace-ir` owned by a function body variant. Project the call-sequencing graph from the shared traversal before applying its existing call-only compaction and deduplication. Checker graph compaction must preserve operation order, predicates, and gap coverage. [CFG builder](../../crates/trace-parse/src/cfg_build.rs) · [Call sequencing representation](../USAGE.md#representation)

| Initial IR | Required semantics |
| --- | --- |
| Local assignment | Typed destination and source, including pointer copies, addresses, explicit null, and temporaries. Bind the value computed at the evaluation point. Commit a new binding only on a successor where the store executed. |
| Pointer access | Evaluated raw-pointer read or write through `*`, `->`, or a supported subscript. Carry the pointer operand and source span even when the existing PAG lowering emits no corresponding load or store. |
| Invocation | One occurrence with explicit actuals, optional result, and alternative `CallSiteId` records. Synthetic IPC edges have no synchronous invocation effect. |
| Allocation and release | Ordinary C++ `new` and `delete` for trivial objects, including scalar and array forms. Throwing `new` produces a non-null pointer on normal completion. A null `delete` operand leaves resource state alone. Library acquisitions and releases enter via invocation effects. |
| Predicates and exits | True and false edges carry typed tests on values evaluated at the branch. Start with truthiness and null equality or inequality. Retain short-circuit evaluation, loop back edges, return operands, exceptional outcomes, and ordered handler types. |
| Coverage gaps | Mark unsupported or omitted operations, unresolved control flow, and operand order the checker cannot evaluate precisely. Skip operations in unevaluated operands. |

Use graph-local typed operation and block IDs. Keep original source spans from LineMap, including columns. For calls written in macro replacement lists, preserve spelling and expansion spans and use the expansion for execution ownership. Two operations can share a source span, so event identity comes from lowering and graph placement. Classify each operand's evaluation from its syntax, types, and language mode. The existing call-only walk classifies some operands by their recorded call sites, which provides no evaluation evidence for an expression containing zero calls. [Call source locations](../ANALYSIS.md#call-source-locations) · [CFG operand handling](../../crates/trace-parse/src/cfg_build.rs) · [Sequencing gaps](../USAGE.md#boundaries-and-gaps)

Preserve the distinction between sequenced operations, indeterminately sequenced operand groups, and unsequenced effects. For the first release, evaluate independent operands in a stable order when their read, write, and control effects commute. For interacting operands without a guaranteed order, invalidate affected facts and mark the group partial. Any later enumeration must preserve each language's operand grouping and sequencing rules. [C11 draft, clauses 5.1.2.3 and 6.5](https://www.open-std.org/jtc1/sc22/wg14/www/docs/n1570.pdf) · [C++17 draft, sections on execution and calls](https://www.open-std.org/JTC1/SC22/WG21/docs/papers/2017/n4659.pdf)

Remap checker graphs with the unit's function, variable, call-site, and file maps. Use the existing body retention rules for dependency roots, discarded duplicates, and suppressed weak definitions. Compare the remapped operations, operands, predicates, call bindings, and gaps when deduplicating body variants. Identical call projections can represent different checker graphs. Analyze each retained variant within its link target and record its owner and configuration identity in findings. Apply post-merge replacement and alternative-site updates to the checker invocation through the same occurrence ownership used by sequencing. A dropped operand or call record leaves an explicit gap where the graph depended on it. The graph owns the minimal operands it needs after PAG construction. [Sequencing merge](../USAGE.md#merge) · [Unit merge](../../crates/trace-parse/src/merge.rs) · [Program lifecycle](../../crates/trace-ir/src/program.rs)

## Abstract state and rule interface

Use a forward worklist with a bounded abstract state. Track unreachable control flow separately from reachable states containing unknown values. Branch refinement intersects the current value with the test on that edge. An assignment replaces the value of a known local destination. An indirect write updates every affected candidate conservatively when its target is ambiguous. A join keeps facts sound across predecessors. In particular, a definite fact must hold on every represented incoming alternative. [Clang dataflow analysis](https://clang.llvm.org/docs/DataFlowAnalysisIntro.html)

- **Pointer values.** Track null, non-null addresses or resource identities where known, and unknown values. Recognize null constants in pointer contexts, including C++ `nullptr` and typed uses of C `NULL` or zero. Keep nullable allocation success and failure separate so only success creates a live object.
- **Resource values.** Track a resource kind, an identity in the current abstract state, and live, released, or unknown lifetime state. Copies carry the same identity, including copies passed as arguments. Distinguish a proven release-compatible base pointer from an interior, one-past, or unknown offset. An address or PAG location may be reused across acquisitions. Exact identities require an acquisition proven to execute at most once in the analyzed activation, accounting for repeatable call sites. A resource acquired before a loop can still be released twice inside it. Reassigning a pointer changes that pointer's value while other aliases retain their identity. [C11 draft, clause 7.22.3](https://www.open-std.org/jtc1/sc22/wg14/www/docs/n1570.pdf) · [C++ deallocation](https://eel.is/c++draft/expr.delete)
- **Bounded alternatives.** Retain a small number of distinct states at a program point so a branch predicate and its effects can stay correlated across a join. On overflow, widen at that point to a merged state and keep it in merged mode for the rest of the solve. Start with a per-point cap of eight alternatives and a per-body limit of 50,000 transfers, subject to corpus measurement. Treat widening that loses required evidence as a coverage reason.
- **Unknown effects.** An unmodeled call receiving a pointer by value can affect its reachable object. A call that sees a local slot through a pointer or reference may change the slot. Previously escaped aliases may be reachable by a later call with zero arguments. Invalidate the reachable state the call may change and preserve independent facts such as an unescaped local pointer's binding. After a gap that could add unknown predecessors, withhold definite confidence wherever the gap could bypass a proof. If those destinations cannot be bounded, mark the variant incomplete and withhold its findings.

Keep the rule interface internal to `trace-analysis` initially. A registered rule declares its ID, subscribed operations or exits, and required domains. It evaluates a pre-operation state and returns a violation predicate and evidence requirements. Shared domain code owns transfer and branch refinement, including termination of an alternative after a modeled operation that establishes undefined behavior. Rule selection controls reporting. For a new stateful rule, add a domain with an initial state, transfers, and a join. Keep worklist scheduling, effect application, coverage accounting, and finding emission common. [Clang's transfer and branch interfaces](https://clang.llvm.org/doxygen/DataflowAnalysis_8h_source.html)

Replay subscribed operations against the converged states to produce findings. Record a bounded provenance chain through the transfers that supplied the relevant facts. Retain branch outcomes, assignments or copies, and the acquisition or prior release as applicable. Compare only abstract facts for convergence, and select equivalent provenance deterministically. For a possible finding, require supporting facts from one consistent retained alternative. Trace truncation may shorten that explanation, but the evidence must still identify the operation and the fact that violates its contract.

## C++ declaration signatures

Exact checker contracts require two earlier decisions to be correct. Registration must keep distinct overloads in separate `Function` entries, and call resolution must select the appropriate entry. Today the flow type `TypeDesc::Ptr` erases pointer qualifications, and `Function::reference_params` records whether a parameter binds a reference. A declaration of `pool_free(int *)` can therefore absorb the definition of `pool_free(const int *)`. Matching a contract after that merge has already lost the distinction. [Type representation](../../crates/trace-ir/src/types.rs) · [Symbol registration](../../crates/trace-ir/src/symbol.rs)

1. **Represent declaration types.** In `trace-ir`, add a shared declaration signature to function metadata. Each explicit parameter records its declared type shape before reference-to-address lowering, const and volatile qualification at the represented type layers, and whether it is a value, lvalue reference, or rvalue reference. Reuse interned type shapes and resolve the signature once per declaration. Record member qualification and variadic shape in that same view. Use explicit unknown metadata for declarations the parser cannot characterize. The PAG consumes flow types, and call wiring obtains its reference-binding flag from the declaration metadata where available.
2. **Lower and normalize signatures.** Use the same declarator lowering for prototypes and definitions, including unnamed parameters and out-of-class definitions. Capture qualifications and reference kinds before building flow types, even when the TU has only one declaration of a name. Resolve aliases and reference collapsing. Apply the language's parameter adjustments, including array/function decay and removal of top-level cv on by-value parameters. Preserve pointee and referent qualification. The canonical signature compares `int *const` and `int *` as the same by-value parameter, while `const int *`, `T &`, and `T &&` retain their distinctions. Use explicit parameter positions that exclude the implicit object argument and preserve pack boundaries. [Parameter type adjustments](https://eel.is/c++draft/dcl.fct) · [References and reference collapsing](https://eel.is/c++draft/dcl.ref)
3. **Use one signature view for symbol identity.** Extend the existing `SymbolTable::explicit_params` view and use it in `redeclaration_compatible` and signature-aware redirects and override matching. Reject known qualification or reference-kind mismatches before any tolerant spelling or arity fallback. Keep scope, C linkage, target ownership, and weak-definition selection in the existing resolver. Remap signature types with the unit's type map before registration and preserve them when a declaration adopts a definition, including shared-header and target merge. Track unresolved identity when information is insufficient to establish which overload owns a body. Carry the supported signature distinctions through exported linking facts for signature-aware reconstruction, with older facts represented as incomplete where they lack this metadata. [Link targets and weak symbols](../ANALYSIS.md#link-targets-and-weak-symbols) · [Linking metadata compatibility](../SQLITE_SCHEMA.md#version-and-capability-contract)
4. **Rank the call using its actuals.** In `trace-parse`, extend the argument description consumed by `viable_overloads` and `rank_overloads` with qualification and value category. Reuse expression typing for locals, casts, and reference-returning expressions. For supported standard conversions, distinguish identity from an added pointer qualification, reject known invalid qualifications and reference bindings, and use lvalue or rvalue category to rank `T &` and `T &&`. A named rvalue-reference variable is an lvalue when used by name. Keep viable candidates when argument metadata is incomplete. Carry that ambiguity to the checker when it affects the transfer. Use the same ranking for call targets and call result typing. [Overload code](../../crates/trace-parse/src/lower.rs) · [Conversion ranking](https://eel.is/c++draft/over.ics.rank) · [Reference binding](https://eel.is/c++draft/over.ics.ref)

## Function effects

Extend `FnModelSet` and the existing `--models` loader with checker contracts in a separate `[[check_model]]` table. Ordinary `[[model]]` entries replace the same-name solver model. Separate registration lets checker contracts be overridden or disabled independently. Use the shared scope and link-target resolver to identify candidate declarations, then match each contract by qualified name and exact signature. Apply library contracts only to applicable library declarations or explicitly configured equivalents. Treat user-declared contracts as analysis assumptions and record the selected contract in evidence. [Function model matching and configuration](../MODELS.md#model-matching) · [Model registration code](../../crates/trace-analysis/src/summaries.rs)

The required `signature.params` array lists explicit parameter types in order. Use `[]` for a zero-parameter declaration. Optional `variadic`, `member_cv`, and `member_ref` fields default to non-variadic and unqualified. Resolve each selector in the declaration's scope and compare it against the shared [declaration signature](#c-declaration-signatures). Validate effect indices against the selected declaration. A missing or unsupported signature prevents an exact model match. Infer from a body when its binding is established. When overload selection itself is uncertain, keep the applicable alternatives and an opaque outcome for missing candidates. Later files replace the same qualified-name and canonical-signature entry. An empty effect list disables that exact entry and permits body inference.

| Effect | Transfer |
| --- | --- |
| Acquire | A successful result produces a live resource identity of a named kind. Specify the failure value or outcome when applicable. |
| Release | Check the named argument's identity and state, then transition the resource on a valid release. Specify the resource kind and what null or another invalid sentinel means for the API. |
| Require non-null | Check a pointer argument at entry. Then apply the call's inferred or modeled post-call effects, or opaque invalidation when the effects are unknown. |

Preconditions run before transfer. A precondition-only model uses the retained body when eligible and otherwise invalidates the opaque call's reachable footprint. A replacement transfer requires `complete_effects = true` and an explicit supported outcome description. This is a claim that the declared effects cover the relevant return, resource transitions, and writes, with no additional tracked writes. It also states whether the call can throw. A precondition alone cannot supply that transfer. Select one transfer for each target so the engine applies a release only once. [Call transfer](INTERPROCEDURAL.md#call-transfer-and-summary)

A project can describe a custom pool with the proposed TOML fields below. The release effect binds to explicit parameter zero on the `int *` overload. An overload taking `const int *` can have its own contract or use body inference.

```toml
version = 1

[[check_model]]
name = "project::pool_alloc"
signature = { params = [] }
complete_effects = true
may_throw = false
effects = [{ kind = "acquire", resource = "project_pool", failure = "null" }]

[[check_model]]
name = "project::pool_free"
signature = { params = ["int *"] }
complete_effects = true
may_throw = false
effects = [{ kind = "release", resource = "project_pool", param = 0, null = "noop" }]
```

Apply each target and outcome to the same evaluated argument state before joining successors. The first release infers effects from resolved synchronous callees with retained bodies and supports complete contracts for external APIs and overrides. Unresolved, unsupported, and budget-limited cases use conservative fallbacks with coverage reasons. [Interprocedural design](INTERPROCEDURAL.md#call-transfer-and-summary) · [Execution contexts](../MODELS.md#execution-contexts)

## Findings and coverage

- **Definite** means the violation holds on every reachable incoming abstract alternative at the operation in the analyzed body or call context, with modeled control flow and complete facts needed for the proof. For double free this includes the same resource identity and prior release.
- **Possible** means a retained, consistent abstract alternative supports the violation, while other incoming states or coverage prevent the definite claim. Include the evidence and a reason when relevant precision was lost. An abstract alternative may still be infeasible in the full program.
- **Incomplete coverage** records the applicable limit by rule and body variant, with an operation when available. Track gaps separately from abstract values so an independent, fully supported proof can survive an unrelated gap. Unknown input alone supplies no violation evidence. Withhold findings for a body stopped before convergence and for an unbounded control-flow gap. The [edge-case matrix](EDGE_CASES.md) specifies how the initial rules handle these conditions.

Use original spans, a rule ID, a confidence level, body identity, proof scope, and ordered evidence steps. Keep deterministic evidence and ordering across job counts. Expose findings and coverage through a shared SQLite export and inspect API, with a capability marker for enabled rule IDs. This supports a distinct result for a completed run with zero findings, a partial run, and a database built without checks. [Cross-call evidence](INTERPROCEDURAL.md#findings-across-calls) · [Implementation plan](IMPLEMENTATION.md)
