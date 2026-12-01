# Interprocedural checker design

The first release follows resolved synchronous calls into retained C and C++ bodies, including calls across translation units in the same link target. A caller can supply a known null value to a helper, learn a pointer result from a helper, or observe that a helper released an object. The same operation graph and rule predicates apply on both sides of a call.

## First release scope

| Across a call | Required support |
| --- | --- |
| Arguments | Carry evaluated raw pointer arguments, nullness, and resource identity into supported formals. Preserve identity when two formals receive the same object. |
| Returns | Carry a known null value, an alias of an input, or a fresh allocation back on the matching normal return. Retain separate alternatives when different return paths have different effects. |
| Side effects | Propagate release of an imported resource back to every caller alias of that object. Propagate a write through a modeled pointer-to-pointer or reference when the actual denotes one exact tracked caller slot. |
| Callee paths | Use facts about actuals to refine branches in the callee. A call can supply evidence for a finding whose primary operation is inside that callee. |
| Boundaries | Use explicit checker contracts on applicable declarations. Track exact or partial exception dispatch and treat unresolved calls, ambiguous body variants, unsupported memory effects, and deferred work according to their coverage. |

For example, the allocation and first release in the following C code are inferred from bodies. The diagnostic belongs at the second `free`, with evidence through both calls.

```c
#include <stdlib.h>

static int *make_item(void) { return malloc(sizeof(int)); }
static void dispose(int *p) { free(p); }

void example(void) {
    int *p = make_item();
    if (!p) return;
    dispose(p);
    free(p);
}
```

## Call transfer and summary

1. Resolve the synchronous invocation within the caller's link target and configuration. For each candidate, apply any entry preconditions. Select a complete modeled transfer or infer effects from the retained body variant using the resolved declaration, TU and variant provenance. Use an opaque outcome where those effects or the candidate set are incomplete. Candidate records for one invocation are alternatives with the same input. [Function effects](DESIGN.md#function-effects) · [Link targets and weak symbols](../ANALYSIS.md#link-targets-and-weak-symbols)
2. Project the caller state onto the callee's explicit formals, supported receiver if available, exact exposed slots, and reachable tracked resources. Canonicalize object and slot identities by input position and alias relation. Treat by-value formals as new slots. A write to such a formal affects the callee's copy, and a release through it affects the shared object. An unsupported read or write invalidates affected state through the usual opaque-effect transfer.
3. Run the existing worklist on the callee graph with those facts. Compute normal and exceptional outcomes with changed input slots, resource states, and coverage. Keep return values on their normal outcomes and retain the exception type or an explicit unknown type on each exceptional outcome. Record a violation inside the callee as a finding template with local source spans and references to the input facts that support it. A proven nonreturning outcome has no normal continuation.
4. Apply each outcome back to the invocation that produced it. Map input slots and resources through that invocation's binding. Commit a return assignment on the normal successor after applying callee effects. Exceptional successors carry only effects of their corresponding paths. Preserve caller state outside the callee's effect footprint. Instantiate any fresh exported identity relative to this invocation. Two independent calls to the same allocator wrapper produce two distinct objects. An origin inside a loop or reached from a repeatable call occurrence is summarized whenever the caller cannot establish a single instance.

The initial implementation uses a demand-driven cache of abstract input and output states. Cache by retained body variant and normalized input state, including modeled values, alias relations, affected resource states, and relevant coverage. Keep provenance symbolic in cached summaries. On a cache hit, bind input evidence to this caller and keep the original callee spans. A new domain defines how to project its inputs and remap its effects through the same call binding. The worklist, cache, and evidence machinery serve every rule.

## Synchronous call candidates

Take the checker candidate view from the solver's source-level call resolution before `callback_edges` and synthetic IPC edges are appended. The current solver can expose that prefix through its internal API and use the full edge list for existing graph consumers. This retains genuine indirect calls even when the same site and target also appear in an invocation model. Exclude edges whose only origin is callback modeling. These can have `ResolutionKind::Indirect` and no `execution_contexts` row, as when a `std::bind` object is built and discarded. Apply the wrapper's own transfer at the construction site. Follow a callback synchronously at a resolved invocation in an analyzed body. [Solver callback edge construction](../../crates/trace-analysis/src/solver.rs) · [Callable wrappers](../MODELS.md#callable-wrappers)

## Exceptional dispatch

Record the checker graph's handlers in source order, with canonical catch types and the catch-all marker. Dispatch a typed exceptional outcome to the first matching handler under C++ handler rules. If no handler matches, continue unwinding to the outer landing or function boundary. A rethrow uses the active exception type when known. A throw that escapes a known nonthrowing function terminates that alternative. Keep memory effects paired with the exception that produced them. [CFG builder](../../crates/trace-parse/src/cfg_build.rs) · [C++ handler matching and order](https://eel.is/c++draft/except.handle)

For an unknown thrown type or unresolved match, preserve each feasible first handler and any feasible propagation to the outer scope. Mark destinations that depend on imprecise dispatch as partial and withhold definite confidence there. A catch-all that is the only feasible destination can be selected exactly even for an unknown type. A shared call-sequencing landing with edges to each handler supplies topology for this transfer. The checker uses the ordered type predicates to determine reachability.

## Recursion and bounded work

Analyze each retained body from an unconstrained entry and analyze supported call contexts on demand as those roots reach calls. Use stable root, call, and candidate order. Bound active call depth, distinct abstract inputs per body variant, and aggregate checker transfers. Proposed initial limits are eight active calls, eight specialized inputs per variant, and a run-wide transfer cap to be calibrated on the pinned corpora. These are in addition to the per-body worklist limit. Record effective budgets and cutoff counts for corpus evaluation. [Clang's interprocedural depth and budget controls](https://clang.llvm.org/docs/analyzer/developer-docs/IPA.html)

- **Recursive re-entry.** On a reachable call to a body variant already active on the analysis stack, apply the opaque call transfer and record a recursion gap before consulting the cache. This covers direct and mutual recursion and retains any base case reached before re-entry. A later improvement can solve summaries to a fixpoint over recursive call-graph components.
- **Unavailable or uncertain calls.** Complete modeled effects and supported bodies give outcomes. When target completeness or body selection is uncertain, include a conservative unknown outcome for the missing possibilities. Invalidate affected exposed slots and resource facts and preserve independent caller state. Treat shared state reachable by deferred work according to the existing execution-context boundary.
- **Exhausted context, depth, or transfer budget.** Fall back at a call that exceeds its context or depth limit and propagate the reason through the summary. Reuse only converged outcomes independent of an active stack or a transient budget cutoff. A callee that stops before convergence supplies the opaque effect if its caller can continue. A run-wide transfer cutoff records coverage for stopped and unscheduled roots. Independent converged findings remain available.

## Findings across calls

Retain the primary operation in the function where it executes. The trace carries the call and return steps needed to connect caller evidence to a callee operation or callee effects to a later caller operation. For example, when a caller passes null to `read_item(p)`, a definite finding inside `read_item` is definite **for that invocation context**. If a single invocation can supply null or a valid pointer, the report must carry the input condition for any contextual definite claim. The call as a whole can support a possible finding.

Store whether the confidence applies to the standalone body or to a concrete analyzed call context. A standalone proof can subsume an equivalent contextual report. Deduplicate remaining reports by rule, operation, variant, and canonical proof scope. Pick evidence deterministically for equivalent proofs and retain the call step that explains the context. Propagate callee coverage to the dependent caller rule while retaining the boundary and its reason.

## Interprocedural acceptance fixtures

| Fixture | Expected result |
| --- | --- |
| Caller acquires a known live resource, calls an unmodeled in-tree release wrapper, then releases the original pointer. | One definite finding at the caller's second release. Evidence shows the invocation and actual release in the wrapper. |
| A wrapper releases only when its pointer argument is null. Another wrapper releases on a separate unknown condition. | The first wrapper leaves a known live non-null resource intact. The second can produce a possible finding on a later release, with the releases on one consistent path. |
| A callee releases its input and returns null on one branch, and returns the live input on the other. The caller releases the result only if it is non-null. | The caller observes the correlated outcome. The guarded release yields zero double-free findings. An unguarded dereference of the result can produce a possible null finding. |
| Two calls return objects from the same allocator wrapper. Release each once, including a fixture that calls the wrapper repeatedly in a loop. | Zero double-free findings from reusing an allocation site's identity. |
| Two formals receive the same live pointer, and the callee releases both. A companion call passes two distinct live objects. | One contextual definite finding in the first case. Zero findings in the distinct-object case. |
| Pass null and non-null pointers from different callers to the same dereferencing helper. | A definite finding scoped to the null caller's invocation. No report from the non-null call. |
| Pass a pointer to a dereferencing helper after another helper released it. | The use-after-free extension reports the access in the dereferencing helper and traces the release through the other helper. |
| A callee sets one exact caller slot to null via an out-parameter or C++ reference. Compare with assigning null to a by-value formal. | Only the out-parameter or reference can make the caller's later access definitely null. An ambiguous out-slot records partial coverage. |
| Calls from two TUs resolve to different internal functions with the same spelling. A separate fixture has a known cross-TU external definition. | Use each caller's actual retained definition and configuration. Follow the known cross-TU body and do not mix effects from the other target or variant. |
| A release helper has a normal outcome and a throw before release. Another helper releases before throwing. | Each successor sees the lifetime state for its own exit. A throwing outcome bypasses assignment of the normal result. |
| A helper throws an `int`. The caller places a null dereference in both `catch (double)` and the following `catch (int)`. A companion fixture throws through an opaque call. | The typed outcome reaches only the integer handler, which yields the sole definite finding. The unknown outcome marks affected handler edges partial and yields no definite finding based on imprecise dispatch. |
| Two callers share an abstract input shape, but supply different source evidence. | Reuse the summary and bind each reported call's evidence to the correct invocation. |
| Direct recursion, mutual recursion, missing definitions, and forced call depth or context limits. | Analysis terminates. The affected boundary and reason are visible and fallback creates no definite finding from a missing effect. A complete independent proof remains visible. |
| A complete checker contract overrides an inferred in-tree effect. Disable that contract in a companion fixture. | The selected contract supplies the effect once in the first case. The second case follows the retained body when available. |
| Give `init(int **out, int *in)` a precondition on `out`. The body writes `*out = in`. Invoke it as `init(&p, &value)` when `p` starts null, then dereference `p`. Repeat with only a declaration for `init`. | The body version infers the write and reports zero null dereferences with complete coverage. The declaration version invalidates the caller slot and records partial coverage, yielding no definite finding from the old null value. |
