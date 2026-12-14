# Static checker implementation plan

The first release delivers opt-in interprocedural checks for null dereference and double free, inferred effects for resolved in-tree calls, configurable contracts for external APIs and overrides, and queryable findings. Use-after-free is the extension acceptance test. The [design](DESIGN.md) defines state and confidence. The [interprocedural design](INTERPROCEDURAL.md) defines call transfer and summaries. The [rule catalog](RULES.md) describes follow-up candidates.

## Milestones

### 0 Approve scope and capture baselines

- Obtain explicit design approval for the flow-sensitive checker pass under the [contributor guide](../../AGENTS.md#do-not). Review the operation-level IR boundary, supported calls, summary budgets, variant identity, and the scope of confidence levels.
- Capture the pre-change call graph, arg-flow, PAG, and sequencing outputs for representative fixtures. Record comparable release-build timing and peak memory for canonical HiView and Camera inputs. Use the project's pinned revisions and compiler setup. [Pinned evaluation profiles](../EVAL_REPORT.md#pinned-evaluation-profiles-and-master-comparison--2026-11-19)

### 1 Correct C++ signature identity and overload resolution

- Land the [declaration-signature changes](DESIGN.md#c-declaration-signatures) as an independently testable prerequisite for all analyses. Document the signature representation and overload behavior in [IR.md](../IR.md) and [CXX.md](../CXX.md). Add qualified parameter types and reference kinds in `trace-ir`, then capture them from declarations before flow lowering.
- Pass the same canonical signature into registration and call ranking. Teach `SymbolTable::redeclaration_compatible` and related signature comparisons to reject known mismatches even in their tolerant paths. Remap signature types before TU and target registration. Update the linking facts used by `trace merge` and test current and older metadata against the applicable coverage contract. [Linking metadata](../SQLITE_SCHEMA.md#native-linker-inputs-and-output)
- Carry argument qualification and value category into `viable_overloads` and `rank_overloads` in `lower.rs`. Test the parameter cases below by extending [cpp_overload_diff.py](../../scripts/cpp_overload_diff.py) and checking the resolved edges against Clang. Run the canonical debug corpus checks and review changed declaration identities, call targets, and their downstream effects.
- Capture the **corrected baseline** with this prerequisite in place before adding the checker pass. Review the prerequisite's output differences against the pre-change baseline and record expected changes and their fixture or corpus evidence. Compare affected relations using semantic identity where overload splitting changes numeric IDs. [Release verification](#release-verification)

The first change records lvalue and rvalue reference kinds and uses them to
match in-tree declarations across translation units. It covers reference alias
collapsing and preserves the declared callee when only the other reference
overload has a body. Selection uses known class lvalues to rule out rvalue
references to the same class. Parameter qualification, broader argument
ranking, and linking metadata are the remaining work in this milestone. Apply
the new identity to declaration-only dependency headers when argument ranking
is available.

### 2 Lower operations and merge checker graphs

- Add the graph, typed IDs, operands, and predicates in `trace-ir`. Document the IR in [IR.md](../IR.md) before adding the types. Keep storage proportional to the recorded operations, blocks, and immediate order edges.
- In `trace-cxx`, add an opt-in recording flag at the same indexing boundary as call sequencing. Extend `CfgRecorder` to associate typed operations with lowering nodes and to roll back those records with speculative lowering. Use the existing CFG walk for placement and project the call-sequencing view when requested.
- Record local declaration initializers and pointer assignments, evaluated raw-pointer accesses, call inputs and results, allocation and release, branch tests, and exits. Capture thrown types when available and ordered handler descriptors. Begin with plain pointer locals, `*`, raw-pointer `->`, supported subscripts, and C++ scalar and array allocations of trivial objects. Flag class cleanup, overloaded operators, and complex memory operations when they can affect an enabled check.
- Remap checker graphs in unit and target merge, including types used for exception dispatch and post-merge call-site replacements and alternative sites. Preserve variant differences visible in operands, predicates, callee bindings, and gaps. Apply the body retention rules and ensure checker data survives active header and configuration indexing modes. [Unit merge](../../crates/trace-cxx/src/merge.rs) · [Existing sequencing merge](../USAGE.md#merge)
- Verify operation ordering, original spans, remapping, and disabled-mode compatibility before relying on the graphs in `trace-analysis`.

### 3 Implement the engine and function models

- Put the bounded worklist and domains in a checker module in `trace-analysis`. The engine takes a graph and a read-only context for call resolution and models. Unit tests can construct graphs without parsing or SQLite.
- Implement entry state, local assignment, edge refinement, join, convergence, and coverage accounting. Add identity for acquisitions outside cycles, conservative summary handling within cycles, and invalidation for opaque calls and memory. Use deterministic point and candidate ordering with configurable internal budgets for tests.
- Add and validate selectors against the shared declaration signature from milestone 1. Implement entry preconditions and complete effects in `summaries.rs`. Wire separate `[[check_model]]` registration through `--models` and seed applicable contracts for `malloc`, `calloc`, and `free`. Document contract semantics and per-overload overrides in [MODELS.md](../MODELS.md).
- Use trusted non-null, allocation, and release contracts in focused fixtures. Treat complex effects such as `realloc`, class destructors outside the initial subset, indirect writes with untracked aliases, and calls that may escape synchronously modeled control flow as coverage gaps where they affect the result.

### 4 Infer effects across function calls

- Add a call transfer in `trace-analysis` over the solver's source-level candidates. Capture those candidates before callback and IPC augmentation. Preserve target, TU, and configuration scope and group alternative records from one invocation. Apply entry preconditions alongside the selected complete contract, retained body, or opaque memory transfer. [Synchronous call candidates](INTERPROCEDURAL.md#synchronous-call-candidates)
- Map actual raw pointer values, resource identities, and exact exposed slots into formals. Run the same body worklist on the projected input. Return normal and typed or unknown exceptional outcomes with correlated resource and slot effects and coverage. Apply effects to the matching caller and dispatch exceptions by ordered handler matching. [Exceptional dispatch](INTERPROCEDURAL.md#exceptional-dispatch)
- Cache converged summaries by normalized input and retained variant. Bind imported identities back to the caller and instantiate fresh exported identities at the call occurrence. Rebind provenance on every use. Bound call depth, active recursion, distinct contexts per variant, and total transfers with explicit coverage for each fallback. [Summary and budget contract](INTERPROCEDURAL.md#recursion-and-bounded-work)

### 5 Implement the first rules and verify extension

- Register `null-deref` on supported evaluated pointer accesses and `double-free` on release effects and supported `delete` operations. Keep the common pointer and resource transfers active for any rule that needs them.
- Generate findings after convergence from pre-operation facts. Carry call and return evidence across summary application, preserve the location of the primary operation, and label contextual findings. If the trace exceeds its storage budget, retain the primary operation, causative step, and any invocation needed to explain the proof scope.
- Register `use-after-free` as an extension check. Its implementation should add the rule predicate, evidence selection, and fixtures using the existing access and release state. This milestone demonstrates extension through the checker interface before committing to a public plugin API.

### 6 Wire the CLI and export

- In `trace-cli`, add an opt-in rule list and an inspection command. A proposed interface is `trace analyze <ROOT> --checks null-deref,double-free -o <DB>` and `trace inspect <DB> checks --rule double-free --format json`. Validate names before indexing and deduplicate selections deterministically. Enable checker recording independently of `--sequencing`.
- Run the pass from the analysis API after the Andersen solve. Return typed results to callers and leave rendering and storage to the CLI and database layers. Existing C ABI entry points keep their current behavior and contracts during the first release.
- In `trace-db`, add optional `check_findings`, `check_evidence`, and `check_coverage` relations and a marker with enabled rule IDs and run status in `analysis_run.options_json`. Keep findings joinable to the complete function relation, including lambda bodies. A finding stores rule ID, confidence, proof scope, owner, variant, operation ID within that variant, original span, and message. Evidence rows store an ordered role, span, and detail, including invocation and return steps when applicable. Coverage rows identify the affected rule, body, context or call boundary when applicable, reason, and operation when available. Write the marker and relations in the existing export transaction in both minimal and full modes. [SQLite capability contract](../SQLITE_SCHEMA.md#version-and-capability-contract)
- Return status, findings, and applicable coverage in structured inspection output. A rule filter selects the rule's coverage as well as its findings. Confidence and source filters can hide findings without changing whether the selected rule ran or encountered a gap. Distinguish disabled or unavailable, completed with zero findings, and partial. Treat inconsistent markers and tables as a read error. Initial `trace merge` outputs have check capability unavailable because the merged database represents reconstructed call graphs. Document flags and semantics in the [CLI reference](../../OPTIONS.md) and [schema reference](../SQLITE_SCHEMA.md).

### 7 Evaluate and expand

- Run the acceptance cases below, workspace tests, and canonical debug evaluation. Compare checked and unchecked exports at fixed inputs and options. Record corpus timing, incremental peak memory, finding counts by rule and confidence, cache reuse, and context, depth, and transfer cutoffs in [EVAL_REPORT.md](../EVAL_REPORT.md).
- Review a reproducible sample by rule and confidence on both corpora. Record confirmed problems, false positives, and cases requiring context. Investigate uncorrelated evidence and false definite findings before expanding the supported subset.
- After the extension test, add a null-argument rule that uses entry preconditions and an allocation-family mismatch rule. Try modeled streams next. Use reviewed false negatives to prioritize richer alias and ownership effects, indirect call coverage, or fixpoint summaries for recursive call-graph components.

## Acceptance criteria

Each positive fixture checks the exact rule, body variant, original source line and column, confidence, proof scope, and required evidence. Each clean fixture checks for zero relevant findings and the expected coverage status. Each fallback fixture checks the affected rule and reason and whether evidence survives independently of the gap. Cover the [edge-case matrix](EDGE_CASES.md) and [interprocedural fixtures](INTERPROCEDURAL.md#interprocedural-acceptance-fixtures) at the lowest layer that can verify them. Carry a contextual callee finding and a caller finding caused by an inferred effect across TUs through the CLI and SQLite. Use test-local scratch trees and databases as specified in the [contributor guide](../../AGENTS.md#tests).

### Signature identity and call resolution

| Fixture | Expected result |
| --- | --- |
| Declare `project::pool_free(int *)` and define the no-op `project::pool_free(const int *)`. Add both complete definitions in a companion fixture. Exercise same-TU and cross-TU registration and repeat with checks disabled. | Distinct `FnId` values and the correct declaration or body ownership. Mutable and const pointer actuals resolve to the same overloads as Clang. Apply the release contract only to the mutable overload, and verify a per-signature override or disable. |
| Declare `f(T &)` and `f(T &&)` and define them in another TU. Call with a named object, a named rvalue-reference variable, a temporary, and an xvalue cast. | The prototypes merge with their own definitions and the calls agree with Clang. The two named arguments select the lvalue overload. The temporary and xvalue select the rvalue overload. A contract for one reference kind binds only to that overload. |
| Redeclare a by-value `int *` parameter as `int *const`. Repeat with an alias for the pointer type, adjusted array parameters, and a reference alias that collapses to an lvalue reference. | Each equivalent redeclaration retains one function identity. Pointee or referent qualifications and uncollapsed reference-kind differences distinguish overloads. |
| Compare qualification addition, invalid qualifier removal, and a call whose qualified actual or reference category is unknown. | Known calls select the same overload as Clang, including an exact mutable pointer match over a qualification conversion. Uncertain calls retain applicable candidates and incomplete coverage wherever a missing candidate could affect a finding. |
| Reconstruct dispatch from newer linking facts, then repeat with an older input that lacks qualification or reference-kind metadata. | New facts retain the known overload distinction. Older facts remain readable and carry incomplete signature information at that boundary. |

### Rule behavior

| Fixture | Expected result |
| --- | --- |
| Assign `nullptr` then write through `*p`. Repeat with C `NULL` and pointer-context zero. | One definite null dereference at the write with the null source as evidence. |
| Read `p->field` on the branch where `p == nullptr`. | One definite null dereference at the member access. Trace includes the null branch. |
| Assign null on one branch and a valid address on the other. Dereference after the join. | One possible finding, supported by the null assignment and its branch. |
| Check `if (!p) return;` and then dereference. Also exercise `p && *p` and a dead branch. | Zero null-dereference findings with complete coverage. |
| Refer to `*p` inside supported unevaluated operands, including C++ `sizeof` on a non-VLA type. | Zero findings from the unevaluated expression. |
| Dereference a parameter with an unconstrained pointer value and no null evidence. | Zero findings. A branch that explicitly tests and takes the null case supplies evidence in the companion fixture. |
| Allocate successfully, copy `q = p`, then release `p` and `q`. | One definite double-free finding at the second release with the first release as evidence. |
| On one branch release `p`, then release it at a join reached by both arms. | One possible finding supported by the earlier release on that branch. |
| Release `p` once in each of two mutually exclusive branches. | Zero double-free findings with complete coverage. |
| Release `p`, set `p` to null, and release it again. In a companion fixture, retain `q = p` before the reset and release `q` after it. | Zero findings for releasing null and one definite finding for releasing the retained alias. |
| Release a pre-loop allocation on consecutive iterations of a loop with a tracked repeated path. Compare with allocation and one release inside each iteration. | One possible double free for the pre-loop allocation with repeat-path evidence. Zero double-free findings from conflating loop allocations, with summary loss recorded if it obscures precise state. |
| Use `new` and `delete` on a supported trivial type. Run the matching double-release and null-delete cases. | Same release-state behavior as the analogous C cases. |
| Replace a release with a qualified project wrapper described by `--models`. Include a same-spelled unrelated function and an incompatible signature. | The wrapper participates in findings. Only the selected applicable declaration receives the contract. |
| Dereference a retained alias after release. Compare with a version assigning that alias a fresh live value before the access. | Use-after-free finds the first case with release evidence. The second case yields zero use-after-free findings using the same IR and transfer functions. |

### Framework behavior

| Area | Required result |
| --- | --- |
| Operation order | Assignment, call result, branch, and dereference fixtures identify their actual evaluation points. Interfering unordered operands leave coverage evidence if order is abstracted away. |
| Control flow and state | Test unreachable versus unknown, monotone transfer, join and widening behavior, and termination on cyclic graphs. A pair of contradictory tests on an unchanged tracked value yields zero findings from the infeasible path. |
| Variant isolation | Analyze a header under two configurations with identical call order and different null assignments. Produce only the findings supported by the respective variants. Equivalent checker bodies deduplicate across TUs. Link-target and suppressed-weak fixtures exercise the same body retention rules as the main pipeline. |
| Calls and alias effects | A valid model can preserve a known local pointer. An opaque call receiving its address invalidates affected state and records coverage. Calls with multiple alternatives form separate transfers, including an unknown alternative when candidate resolution is incomplete. A partial Andersen solve never establishes exhaustive target coverage. Overriding or disabling a checker contract leaves the existing call graph and solver effects identical. |
| Source identity | Macro-generated findings preserve original spelling and expansion attribution as applicable. Two evaluated operations sharing a mapped source span remain individually identifiable. |
| Coverage and limits | Force an unsupported construct, an omitted call, an alternative-cap overflow, and a worklist-budget stop. Exercise the solver's wall-clock cutoff separately and verify partial candidate coverage when it fires. Report the matching reason. Withhold stopped-body findings and still report an independently converged body's results. Unaffected facts retain usable evidence. |
| Rule composition | Run the two initial rules and the extension rule separately and together. Each of the three gives the same findings and confidence for the same bodies and budgets. Count transfers independently of the number of reporting rules. The use-after-free extension uses the existing graph, resolution, worklist, and lifetime transfer. |
| Reproducibility | Disable the wall-clock solver cap with `--solve-budget-secs 0`. Use an unlimited or fixed `--solve-budget-pops` setting and control the `TRACE_SOLVE_BUDGET_POPS` override. Repeated runs and different `--jobs` must then produce identical normalized findings, evidence, coverage, and existing analysis relations for the same inputs. Ignore run metadata such as timestamps. |
| Export compatibility | Export findings and coverage in both minimal and full mode. Compare established call graph, arg-flow, PAG, and sequencing results with checks off against the corrected baseline from milestone 1. Compare the same relations with checks on and off in the completed build at identical settings. This includes the call-sequencing projection when sequencing is enabled. |
| Inspect behavior | Rule and confidence filters agree in text and JSON. Both show the primary callee or caller location and the call steps for a contextual proof. An old or merged database reports the capability unavailable. A completed zero-finding run returns an empty result with complete status. A partial run reports coverage even when findings are empty. |

### Release verification

Run the workspace suite and canonical debug checks at the signature prerequisite and after checker integration. Review and recapture expectations for justified overload-resolution changes in the prerequisite. Require checker integration to match the corrected expectations and compare the existing relations with checks off and on. Use the pinned corpus setup. [Pinned evaluation profiles](../EVAL_REPORT.md#pinned-evaluation-profiles-and-master-comparison--2026-11-19)

```powershell
cargo test --workspace
cargo build -p trace-cli
python scripts/eval_check.py --bin target/debug/trace.exe --corpus-base target/eval-corpora --outdir target/eval-debug-canonical --expected scripts/eval_expected_canonical.json hiview camera
```

For release-build measurements, compare the pre-change baseline with the corrected baseline to measure the signature prerequisite. Then compare the corrected baseline, the completed binary with checks off, and the completed binary with both initial rules enabled. Use the same inputs, solver settings, job count, and machine. Record the median of at least three runs per case, peak RSS, and the percentage of bodies with partial checker coverage. The proposed disabled-mode gate is within 5% of the corrected baseline's median elapsed time and peak RSS on both corpora. For enabled checks, record the cost and review the body budgets and coverage before setting a release target. [Memory profiling](../MEMORY_PROFILE.md#reproduce-and-inspect)
