use trace_parse::build_program;
use trace_preproc::PreprocessOptions;

#[test]
fn variant_families_preserve_implicit_aggregate_copy_operands() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("BUILD.gn"),
        "config(\"x\") { defines = [ \"ALT\" ] }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("main.cpp"),
        r#"
struct Table { void (*run)(); };
void copy() {
#ifdef ALT
    Table variant_source{};
    Table variant_destination{variant_source};
#else
    Table base_source{};
    Table base_destination{base_source};
#endif
}
"#,
    )
    .unwrap();

    let check = |opts| {
        let program = build_program(root, &opts).unwrap();
        assert!(program.variants_merged > 0);
        assert!(program.layouts_unioned);
        let mut operands: Vec<_> = program
            .implicit_copy_vars
            .iter()
            .map(|&id| program.symbols.variable(id).name.as_str())
            .collect();
        operands.sort_unstable();
        assert_eq!(
            operands,
            [
                "base_destination",
                "base_source",
                "variant_destination",
                "variant_source",
            ]
        );
    };
    check(PreprocessOptions::new().with_explore(true));

    std::fs::write(
        root.join("compile_commands.json"),
        serde_json::json!([
            {"directory": root, "file": "main.cpp", "arguments": ["c++", "-c", "main.cpp"]},
            {"directory": root, "file": "main.cpp", "arguments": ["c++", "-DALT", "-c", "main.cpp"]},
        ])
        .to_string(),
    )
    .unwrap();
    check(PreprocessOptions::new());
}

#[test]
fn exploration_preserves_arguments_at_shared_call_sites() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("BUILD.gn"),
        "config(\"x\") { defines = [ \"ALT\", \"EXTRA\" ] }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.c"),
        r#"
void base(void) {}
void alternate(void) {}
void invoke(void (*cb)(void)) { cb(); }
#ifdef ALT
#define CALLBACK alternate
#else
#define CALLBACK base
#endif
#ifdef EXTRA
void extra(void) {}
#endif
int main(void) { invoke(CALLBACK); }
"#,
    )
    .unwrap();
    let program = build_program(dir.path(), &PreprocessOptions::new().with_explore(true)).unwrap();
    assert!(program.variants_merged > 0);
    let mut callbacks: Vec<_> = program
        .symbols
        .call_sites
        .iter()
        .filter(|site| site.callee_name == "invoke")
        .flat_map(|site| site.fn_args().iter())
        .map(|(_, id)| program.symbols.function(*id).name.as_str())
        .collect();
    callbacks.sort_unstable();
    assert_eq!(callbacks, ["alternate", "base"]);
    assert_eq!(
        program
            .symbols
            .call_sites
            .iter()
            .filter(|site| site.callee_name == "cb")
            .count(),
        1,
        "identical shared call sites should stay deduplicated"
    );
}

#[test]
fn variant_does_not_duplicate_header_flow_from_prior_tu() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("BUILD.gn"),
        "config(\"x\") { defines = [ \"ALT\" ] }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("helper.h"),
        r#"
static inline void helper(int **p, int *q) {
    *p = q;
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("a.c"),
        r#"
#include "helper.h"
void fa(int **p, int *q) { helper(p, q); }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("b.c"),
        r#"
#include "helper.h"
#ifdef ALT
void fb_alt(void) {}
#endif
void fb(int **p, int *q) { helper(p, q); }
"#,
    )
    .unwrap();

    let program = build_program(dir.path(), &PreprocessOptions::new().with_explore(true)).unwrap();
    assert!(program.variants_merged > 0);

    let store_count = program
        .flow
        .iter()
        .filter(|fc| matches!(fc, trace_ir::FlowConstraint::Store { .. }))
        .count();
    assert_eq!(
        store_count, 1,
        "helper's *p = *q store should not be duplicated"
    );
}

#[test]
fn variant_does_not_duplicate_file_scope_variables() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("BUILD.gn"),
        "config(\"x\") { defines = [ \"ALT\" ] }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.c"),
        r#"
static int my_global = 42;
#ifdef ALT
void f_alt(void) { (void)my_global; }
#endif
void f_base(void) { (void)my_global; }
int main(void) { return 0; }
"#,
    )
    .unwrap();

    let program = build_program(dir.path(), &PreprocessOptions::new().with_explore(true)).unwrap();
    assert!(program.variants_merged > 0);

    let my_global_vars: Vec<_> = program
        .symbols
        .variables
        .iter()
        .filter(|v| v.name == "my_global")
        .collect();
    assert_eq!(
        my_global_vars.len(),
        1,
        "file-scope variable should not be duplicated by variant merge"
    );
}

#[test]
fn variant_only_function_keeps_parameters_out_of_locals() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("BUILD.gn"), "defines = [ \"ALT\" ]\n").unwrap();
    std::fs::write(
        dir.path().join("main.c"),
        "#ifdef ALT\nvoid added(int value) { int local = value; }\n#endif\n",
    )
    .unwrap();
    let program = build_program(dir.path(), &PreprocessOptions::new().with_explore(true)).unwrap();
    assert!(program.variants_merged > 0);
    let function = program
        .symbols
        .functions
        .iter()
        .find(|f| f.name == "added")
        .unwrap();
    assert_eq!(function.params.len(), 1);
    assert!(!function.locals.is_empty());
    assert!(function
        .params
        .iter()
        .all(|id| !function.locals.contains(id)));
}

#[test]
fn unnamed_parameters_remain_distinct_across_variants() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("BUILD.gn"), "defines = [ \"ALT\" ]\n").unwrap();
    std::fs::write(
        dir.path().join("main.cpp"),
        "void f(int, int) {}\n#ifdef ALT\nvoid added() {}\n#endif\n",
    )
    .unwrap();
    let program = build_program(dir.path(), &PreprocessOptions::new().with_explore(true)).unwrap();
    assert!(program.variants_merged > 0);
    let function = program
        .symbols
        .functions
        .iter()
        .find(|f| f.name == "f")
        .unwrap();
    assert_eq!(function.params.len(), 2);
    assert_ne!(function.params[0], function.params[1]);
    let names: Vec<_> = function
        .params
        .iter()
        .map(|id| program.symbols.variable_by_id(*id).unwrap().name.as_str())
        .collect();
    assert_eq!(names, ["$arg0", "$arg1"]);
    assert!(function.locals.is_empty());
}

/// #143: a configuration that turns a member declaration into a definition
/// at the same site promotes the merged record, not just the first variant's.
#[test]
fn static_member_variant_definition_promotes_declaration() {
    let dir = tempfile::tempdir().unwrap();
    // GN defines are exploration candidates, not the base: the base unit
    // holds the declaration and the explored `DEFINE_CB` variant holds the
    // definition, the order that needs the fast path to adopt metadata.
    std::fs::write(
        dir.path().join("BUILD.gn"),
        "config(\"x\") { defines = [ \"DEFINE_CB\" ] }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.cpp"),
        r#"
typedef void (*Callback)();
void handler() {}
void other() {}
#ifdef DEFINE_CB
#define MEMBER_INIT = handler
#else
#define MEMBER_INIT
#endif
// Both configurations start the member declaration at one original
// column (no `inline`, which would shift it), so the variant's copy takes
// `merge_unit`'s positional `file_vars` fast path; lowering treats an
// in-class initializer as a definition.
struct Holder { static Callback cb MEMBER_INIT; };
void run() { Holder::cb(); }
void set() { Holder::cb = other; }
"#,
    )
    .unwrap();
    let program = build_program(dir.path(), &PreprocessOptions::new().with_explore(true)).unwrap();
    assert!(program.variants_merged > 0);
    let members: Vec<_> = program
        .symbols
        .variables
        .iter()
        .filter(|v| v.lookup_name() == "Holder::cb")
        .collect();
    assert_eq!(members.len(), 1, "{members:?}");
    assert!(
        members[0].is_defined,
        "the defining configuration's metadata is adopted"
    );
    // `trace-parse` cannot depend on `trace-analysis`: assert the IR facts
    // the solver will consume — both configurations' stores into the member.
    let stored: std::collections::BTreeSet<_> = program
        .flow
        .iter()
        .filter_map(|f| match f {
            trace_ir::FlowConstraint::AddrOfFn { dst, callee } if *dst == members[0].id => {
                Some(program.symbols.function(*callee).name.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        stored,
        ["handler".to_string(), "other".to_string()].into(),
        "{stored:?}"
    );
}
