# Static checker framework

**Status** — C++ declaration signature work has started. See [milestone 1](IMPLEMENTATION.md#1-correct-c-signature-identity-and-overload-resolution).

Pathologist can use its C and C++ lowering, call graph, and function models to check properties that depend on execution order across function calls. The first release infers effects from resolved in-tree bodies for null dereference and double free. Use-after-free tests whether a third rule can reuse the same operations, object identities, and lifetime state.

| Document | Contents |
| --- | --- |
| [Design](DESIGN.md) | Operation-level IR, body variants, abstract interpretation, function effects, and reporting |
| [Interprocedural design](INTERPROCEDURAL.md) | Call and return transfer, inferred effects, recursion limits, and cross-function acceptance cases |
| [Edge cases](EDGE_CASES.md) | Supported behavior, conservative fallbacks, and regression cases for the initial release |
| [Rule catalog](RULES.md) | Candidate checks, examples, required facts, and suggested delivery order |
| [Implementation plan](IMPLEMENTATION.md) | Milestones, crate ownership, acceptance fixtures, and release checks |

The design calls for an opt-in pass after the existing Andersen solve. Explicit design approval is required before flow-sensitive implementation under the [contributor guide](../../AGENTS.md#do-not).
