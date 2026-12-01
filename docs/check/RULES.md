# Static check rule catalog

Choose early rules that exercise different properties of the same operation graph. Null dereference checks a value at an access. Double free checks a resource transition. Use-after-free combines those two pieces. File streams then test whether new API contracts can reuse the resource layer.

## Rules that reuse the initial pass

| Rule | Example | Required facts |
| --- | --- | --- |
| Null dereference | `if (!p) return *p;` | Evaluated access and edge refinement. Distinguish a null pointer from an unknown value. |
| Double free | `q = p; free(p); free(q);` | Same resource instance on both releases, release order, and API handling of null. |
| Use after free | `q = p; free(p); return *q;` | Pointer access and release state for the same instance. Keep the first release as evidence. |
| Null argument | `takes_nonnull(nullptr);` | Resolved callee, explicit actual position, and a non-null parameter contract. |
| Mismatched deallocation | `auto p = new int[2]; delete p;` | Allocation and release families. Keep C heap, scalar `new`, array `new[]`, and modeled custom families distinct. |
| Release of non-heap storage | `int n; free(&n);` | Address origin for the value and a release contract limited to heap objects. |

The initial delivery ships the first two rules. Use-after-free serves as the first extension test. The next three can use the same traversal and state while expanding the relevant contracts. Clang and GCC document analogous checks for pointer access, heap lifetime, argument contracts, and deallocation families. [Clang checker reference](https://clang.llvm.org/docs/analyzer/checkers.html) · [GCC analyzer options](https://gcc.gnu.org/onlinedocs/gcc-14.1.0/gcc/Static-Analyzer-Options.html)

## Rules that extend resource tracking

| Rule | Example | Additional capability |
| --- | --- | --- |
| Double close | Close a successfully opened stream twice through copied `FILE *` values. | Model stream identity and `fclose` outcomes. Reuse the release transition and let the stream rule name the violation. |
| Use after close | Read from a closed stream or descriptor. | Model operations that require a live resource. For descriptors, track integer handles, the failure sentinel, aliasing, and reuse of the same integer by a later open. |
| Resource leak | Acquire a stream, then return on an error branch while it is still owned locally. | Track ownership and escape, including transfer by return or out-parameter. Check exit paths and account for cleanup and destructor effects. |
| Unchecked status before use | Read through an output pointer after calling an API that initializes it only on success. | Condition facts on return outcomes, retain the relationship between status and output, and check the dependent operation. |
| Unlock without ownership | On a failed try-lock branch, call unlock on the same mutex. | Track successfully acquired state under the API's return convention and match the mutex identity. |
| Repeated lock acquisition | Lock a known non-recursive mutex twice in one execution context. | Track mutex type and ownership locally. Recursive locks and cross-thread ordering require separate semantics. |
| Borrowed value outlives its owner | Use a pointer from a vector's `data()` after a mutation that can invalidate the storage. | Model borrowed values, relevant mutation outcomes, and the lifetime of the backing storage. |
| Unbalanced retain and release | Release a locally managed reference twice without a matching retain. | Track ownership obligations or a bounded count domain. Model transfer, origin, and conditional decrement semantics. |

Start resource generalization with streams. A descriptor protocol needs integer handle identity and sentinel semantics, and a leaked-resource finding needs an ownership model. Clang documents stream and lock rules, and GCC documents descriptor rules. [Clang checker reference](https://clang.llvm.org/docs/analyzer/checkers.html) · [GCC descriptor checks](https://gcc.gnu.org/onlinedocs/gcc-14.1.0/gcc/Static-Analyzer-Options.html)

## Rules that add analysis domains

| Rule | Example | Additional capability |
| --- | --- | --- |
| Read before initialization | `int x; if (ok) x = 1; return x;` | Declaration, write, and read operations for scalar locals. Distinguish uninitialized state from an initialized value of unknown contents. |
| Escaping stack address | `int x; return &x;` | Local storage identity and return or escape operations. Using a pointer beyond an inner scope also requires scope-exit lifetime events. |
| Division by zero | `if (n == 0) return total / n;` | Typed integer values, comparisons, and division operands. A zero/non-zero domain is sufficient for this example. |
| Out-of-bounds access | `int a[4]; if (i == 4) a[i] = 1;` | Integer ranges, array extent, access width, and subscripts. Dynamic bounds also require tracking allocation sizes and pointer offsets. |
| Dead store | `x = 1; x = 2; return x;` | Backward liveness over the operation graph, including observable writes and alias effects. Add backward traversal when a rule needs it. |
| Unsanitized size at allocation | Pass externally supplied length to a modeled allocation API without applying the required validation. | Configured sources and sinks, propagation through operations, and validation facts tied to the relevant value and its bounds. |
| Lock order cycle | Two functions take the same pair of mutexes in opposite order under execution contexts that may overlap. | Per-body lock-order summaries, shared mutex identity, and cross-context reasoning. Pathologist's execution context facts can seed this analysis. |

For new domains, define the typed operations, entry facts, transfer, join, loss-of-precision behavior, and required evidence. Test that branch refinement removes false positives and that unknown inputs do not invent a violation. GCC and Clang list comparable analyses for uninitialized values, bounds, integer errors, resource state, and tainted sizes. [GCC analyzer options](https://gcc.gnu.org/onlinedocs/gcc-14.1.0/gcc/Static-Analyzer-Options.html) · [Clang checker reference](https://clang.llvm.org/docs/analyzer/checkers.html) · [Pathologist execution contexts](../MODELS.md#execution-contexts)

## Examples that test extensibility

**One operation, two checks.** With `q = p; free(p); return *q;`, the dereference operation supplies the receiver for both null dereference and use-after-free. The two rules query different properties. The positive use-after-free fixture guards against allocation failure before the copy and release. A companion fixture overwrites `q` with a fresh live pointer before the access and expects zero use-after-free findings.

**One resource transition, different APIs.** Model a project pool's acquire and release functions with the same effects as a built-in pair, using a distinct resource kind. The checker should find two releases of a successful acquisition through an alias. A companion fixture uses two distinct acquisitions and expects zero double-release findings. Moving on to streams then exercises custom success values and a live-resource access requirement.

**One rule across two bodies.** Move the first release or the dereference into an in-tree helper. The rule queries the same resource state or pointer value supplied by the inferred summary or call input. Evidence links the violation to its caller and callee. [Cross-function acceptance cases](INTERPROCEDURAL.md#interprocedural-acceptance-fixtures)

**One control-flow graph, a different domain.** For `int x; if (ready) x = 1; return x;`, uninitialized-value checking uses the same branch and join machinery. Its evidence is the declaration and the branch that bypassed the write. A companion fixture writes `x` on both arms and expects zero findings.
