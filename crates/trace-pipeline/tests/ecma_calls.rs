use std::collections::BTreeSet;
use trace_ecma::{build_program, EcmaFacts, EcmaOptions};
use trace_ir::{FnId, Program};

fn edge_names(program: &Program, facts: &EcmaFacts) -> BTreeSet<(String, String)> {
    let (_, analysis) = trace_analysis::analyze_with_options(
        program,
        trace_analysis::AnalyzeOptions {
            retain_points_to: false,
            models: Default::default(),
            solve_budget_pops: None,
            solve_budget_secs: None,
            enable_ipc: false,
        },
    );
    analysis
        .call_edges
        .iter()
        .map(|edge| {
            (
                qualified(program, facts, edge.caller),
                qualified(program, facts, edge.callee),
            )
        })
        .collect()
}

fn qualified(program: &Program, facts: &EcmaFacts, id: FnId) -> String {
    facts
        .function(id)
        .map(|function| function.qualified_name.clone())
        .unwrap_or_else(|| program.symbols.function(id).name.clone())
}

fn assert_edge(edges: &BTreeSet<(String, String)>, caller: &str, callee: &str) {
    assert!(
        edges
            .iter()
            .any(|edge| edge.0.contains(caller) && edge.1.contains(callee)),
        "missing edge ({caller}, {callee}) in {edges:#?}"
    );
}

#[test]
fn lowers_direct_calls_imports_namespaces_and_closures() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("util.ts"),
        "export function helper(): void {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("appManager.ets"),
        "export default namespace appManager {\n  export function preload(): void {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ets"),
        "import { helper } from './util';\n\
         import appManager from './appManager';\n\
         export function main(): void {\n\
           helper();\n\
           appManager.preload();\n\
           const handler = () => { helper(); };\n\
           handler();\n\
         }\n\
         export class Counter {\n\
           inc(): void { helper(); }\n\
         }\n\
         export function useCounter(): void {\n\
           const counter = new Counter();\n\
           counter.inc();\n\
         }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    for (caller, callee) in [
        ("main", "helper"),
        ("main", "appManager.preload"),
        ("main$closure", "helper"),
        ("Counter.inc", "helper"),
        ("useCounter", "Counter.inc"),
    ] {
        assert_edge(&edges, caller, callee);
    }
}

#[test]
fn native_declarations_are_external_functions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("native.ets"),
        "export native function nativePing(): void;\n\
         export function callPing(): void { nativePing(); }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let native = program
        .symbols
        .functions
        .iter()
        .find(|function| function.name.ends_with("#nativePing"))
        .expect("native declaration");
    assert!(!native.is_defined);
    let info = output.facts.function(native.id).expect("ECMA info");
    assert!(info.is_native);
    let edges = edge_names(program, &output.facts);
    assert!(edges
        .iter()
        .any(|edge| edge.0.ends_with("callPing") && edge.1.ends_with("nativePing")));
}

#[test]
fn parent_and_api_root_imports_resolve() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join("lib")).unwrap();
    std::fs::create_dir_all(dir.path().join("api")).unwrap();
    std::fs::write(
        dir.path().join("lib/util.ts"),
        "export function helper(): void {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("api/@ohos.router.d.ts"),
        "export function push(url: string): void;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("src/main.ets"),
        "import { helper } from '../lib/util';\n\
         import { push } from '@ohos.router';\n\
         export function main(): void { helper(); push('x'); }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    assert_edge(&edges, "main", "helper");
    assert_edge(&edges, "main", "push");
}

#[test]
fn external_default_member_calls_stay_visible() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "import foo from 'external-pkg';\n\
         export function main(): void { foo.bar(); }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    assert_edge(&edges, "main", "external-pkg#default.bar");
}

#[test]
fn exported_top_level_initializers_lower_in_module_init() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export function make(): void {}\n\
         export const made = make();\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    assert_edge(&edges, "<module>", "make");
}

#[test]
fn default_namespace_bodies_are_not_lowered_twice() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("ns.ets"),
        "export default namespace N {\n\
           export function helper(): void {}\n\
           export function run(): void { helper(); }\n\
         }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    assert_edge(&edges, "N.run", "helper");
    assert!(
        !edges
            .iter()
            .any(|edge| edge.0 == "<module>" && edge.1.contains("helper")),
        "namespace body attributed to module init: {edges:#?}"
    );
}

#[test]
fn field_closure_this_resolves_the_class() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export class C {\n\
           private handler = () => { this.run(); };\n\
           run(): void {}\n\
         }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    assert_edge(&edges, "C.handler", "C.run");
}

#[test]
fn new_receiver_keeps_imported_module() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("util.ts"),
        "export class Base { run(): void {} }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ets"),
        "import { Base } from './util';\n\
         export function main(): void {\n\
           const b = new Base();\n\
           b.run();\n\
         }\n",
    )
    .unwrap();

    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let program = &output.program;
    let edges = edge_names(program, &output.facts);
    assert_edge(&edges, "main", "Base.run");
}

#[test]
fn javascript_callable_values_cross_scopes_parameters_and_returns() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.js"),
        r#"
        function a() {}
        function b() {}
        function native() {}
        function invoke(callback) { callback(); }
        function make(flag) { return flag ? a : b; }
        function main(flag) {
            native();
            const callback = a;
            { const callback = b; callback(); }
            callback();
            later();
            function later() { a(); }
            const indirectFactory = make;
            indirectFactory(flag)();
            const apply = callback => callback();
            apply(b);
            invoke(a);
            let reassigned = a;
            if (flag) reassigned = b;
            reassigned();
            if (flag) { var after = b; }
            after();
        }
    "#,
    )
    .unwrap();
    let (output, result) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let graph = result
        .call_edges
        .iter()
        .map(|edge| {
            let site = output
                .program
                .symbols
                .call_site_by_id(edge.call_site)
                .unwrap();
            (
                site.callee_name.as_str(),
                qualified(&output.program, &output.facts, edge.callee),
            )
        })
        .collect::<BTreeSet<_>>();
    for (spelling, callee) in [
        ("native", "native"),
        ("indirectFactory(flag)", "a"),
        ("indirectFactory(flag)", "b"),
        ("callback", "a"),
        ("callback", "b"),
        ("reassigned", "a"),
        ("reassigned", "b"),
        ("after", "b"),
    ] {
        assert!(
            graph.contains(&(spelling, callee.to_owned())),
            "{spelling} -> {callee}: {graph:#?}"
        );
    }
    assert!(graph
        .iter()
        .any(|(spelling, callee)| *spelling == "later" && callee.starts_with("main$closure@")));
    let callback_targets = result
        .call_edges
        .iter()
        .filter(|edge| {
            let site = output
                .program
                .symbols
                .call_site_by_id(edge.call_site)
                .unwrap();
            site.span.line == 10 || site.span.line == 11
        })
        .map(|edge| {
            (
                output
                    .program
                    .symbols
                    .call_site_by_id(edge.call_site)
                    .unwrap()
                    .span
                    .line,
                qualified(&output.program, &output.facts, edge.callee),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        callback_targets,
        BTreeSet::from([(10, "b".into()), (11, "a".into())])
    );
}

#[test]
fn reexports_respect_explicit_precedence_and_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    for (path, source) in [
        (
            "a.ts",
            "export function run() {}
export default function unique() {}
",
        ),
        (
            "b.ts",
            "export function run() {}
",
        ),
        (
            "ambiguous.ts",
            "export * from './a';
export * from './b';
",
        ),
        (
            "first.ts",
            "export * from './second';
",
        ),
        (
            "second.ts",
            "export * from './first';
export * from './b';
export { run } from './a';
",
        ),
        (
            "bridge.ts",
            "import { run } from './first';
export { run as forwarded };
",
        ),
        (
            "main.ts",
            "import { forwarded } from './bridge';
import { run } from './ambiguous';
import { default as alias } from './a';
function main() { forwarded(); run(); alias(); }
",
        ),
    ] {
        std::fs::write(dir.path().join(path), source).unwrap();
    }
    let (output, result) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let graph = result
        .call_edges
        .iter()
        .map(|edge| {
            let site = output
                .program
                .symbols
                .call_site_by_id(edge.call_site)
                .unwrap();
            (
                site.callee_name.as_str(),
                output
                    .facts
                    .function(edge.callee)
                    .unwrap()
                    .symbol_key
                    .as_str(),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        graph,
        BTreeSet::from([
            ("forwarded", "ecma:a.ts#run"),
            ("run", "ecma:external#./ambiguous#run"),
            ("alias", "ecma:a.ts#unique"),
        ])
    );
    assert!(output
        .program
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.message.contains("ambiguous star export")));
    let bridge = output
        .facts
        .exports
        .iter()
        .find(|export| export.exported_name == "forwarded")
        .unwrap();
    assert_eq!(bridge.span.line, 2);
}

#[test]
fn overloads_target_the_body_and_new_receivers_keep_the_constructor() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
        export function overloaded(arg: number): number;
        export function overloaded(arg: string): string;
        export function overloaded(arg: unknown): unknown { return arg; }
        class Service {
            constructor() {}
            method() {}
        }
        function use() {
            overloaded(1);
            new Service().method();
        }
    "#,
    )
    .unwrap();
    let (output, result) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    assert_eq!(result.call_edges.len(), 3);
    for edge in &result.call_edges {
        assert!(output.program.symbols.function(edge.callee).is_defined);
    }
    let export = output
        .facts
        .exports
        .iter()
        .find(|export| export.exported_name == "overloaded")
        .unwrap();
    let target = result
        .call_edges
        .iter()
        .find(|edge| output.facts.function(edge.callee).unwrap().name == "overloaded")
        .unwrap();
    assert_eq!(
        export.symbol_key,
        output.facts.function(target.callee).unwrap().symbol_key
    );
    assert_eq!(export.span.line, 4);
}

#[test]
fn qualified_reexports_resolve_and_static_methods_keep_their_receiver() {
    let dir = tempfile::tempdir().unwrap();
    for (path, source) in [
        (
            "service.ts",
            r#"
            export function staticOnly() {}
            export function instanceOnly() {}
            export default class Service {
                static run() { staticOnly(); }
                run() { instanceOnly(); }
            }
        "#,
        ),
        ("barrel.ts", "export * as service from './service';"),
        (
            "main.ts",
            r#"
            import * as barrel from './barrel';
            function main() {
                barrel.service.default.run();
                new barrel.service.default().run();
            }
        "#,
        ),
    ] {
        std::fs::write(dir.path().join(path), source).unwrap();
    }
    let (output, result) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let barrel = output.facts.module_by_key["barrel.ts"];
    let barrel_exports: Vec<_> = output
        .facts
        .exports
        .iter()
        .filter(|export| export.module == barrel)
        .map(|export| export.exported_name.as_str())
        .collect();
    assert_eq!(barrel_exports, ["service"]);
    let calls: Vec<_> = result
        .call_edges
        .iter()
        .filter(|edge| output.facts.function(edge.caller).unwrap().name == "main")
        .collect();
    assert_eq!(calls.len(), 2);
    for (call, expect_static) in calls.into_iter().zip([true, false]) {
        let target = output.facts.function(call.callee).unwrap();
        assert_eq!(target.qualified_name, "Service.run");
        assert_eq!(
            output
                .program
                .symbols
                .function(call.callee)
                .is_static_member,
            expect_static
        );
    }
}

#[test]
fn type_only_exports_preserve_identity_without_providing_runtime_targets() {
    let dir = tempfile::tempdir().unwrap();
    for (path, source) in [
        ("service.ts", "export class Service { static run() {} }"),
        ("barrel.ts", "export type { Service } from './service';"),
        ("bridge.ts", "export * from './barrel';"),
        (
            "main.ts",
            "import { Service } from './bridge'; Service.run();",
        ),
    ] {
        std::fs::write(dir.path().join(path), source).unwrap();
    }
    let (output, result) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let rows: Vec<_> = output
        .facts
        .exports
        .iter()
        .filter(|export| export.exported_name == "Service")
        .collect();
    assert_eq!(rows.len(), 3, "{rows:#?}");
    assert!(rows
        .iter()
        .all(|export| export.symbol_key == "ecma:service.ts#Service"));
    assert_eq!(rows.iter().filter(|export| export.is_type_only).count(), 2);
    let targets = result
        .call_edges
        .iter()
        .map(|edge| output.facts.function(edge.callee).unwrap());
    assert!(targets
        .into_iter()
        .all(|target| target.kind == trace_ecma::EcmaFunctionKind::External));
}

#[test]
fn ecma_argument_slots_and_live_callable_cells_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("provider.js"),
        r#"
        export function first() {}
        function second() {}
        first = second;
        export const alias = first;
    "#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("entry.js"),
        r#"
        import { alias } from "./provider.js";
        function a() {}
        function b() {}
        function invoke(x, y) { x(); y(); }
        invoke(a, b);
        function invokeInline(x, y) { x(); y(); }
        invokeInline(() => a(), () => b());
        alias();
        const f = function self() { self(); };
        function loop() {
            const f = a;
            for (const f of [b]) { f(); }
            for (const f in {}) { f(); }
            f();
        }
        function assign() {
            let f;
            f ??= a;
            f ||= b;
            f &&= alias;
            f();
        }
    "#,
    )
    .unwrap();
    let (output, result) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let (program, facts) = (&output.program, &output.facts);
    let targets = |caller: &str, spelling: &str| {
        result
            .call_edges
            .iter()
            .filter_map(|edge| {
                let site = program.symbols.call_site_by_id(edge.call_site)?;
                (qualified(program, facts, edge.caller) == caller
                    && site.callee_name.as_str() == spelling)
                    .then(|| qualified(program, facts, edge.callee))
            })
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(targets("invoke", "x"), BTreeSet::from(["a".into()]));
    assert_eq!(targets("invoke", "y"), BTreeSet::from(["b".into()]));
    for (spelling, expected) in [("x", "a"), ("y", "b")] {
        let closures = targets("invokeInline", spelling);
        assert_eq!(closures.len(), 1);
        let closure = closures.first().unwrap();
        assert_eq!(
            targets(closure, expected),
            BTreeSet::from([expected.into()])
        );
    }
    assert_eq!(
        targets("<module>", "alias"),
        BTreeSet::from(["first".into(), "second".into()])
    );
    assert_eq!(
        targets("assign", "f"),
        BTreeSet::from(["a".into(), "b".into(), "first".into(), "second".into()])
    );
    let recursion = targets("f", "self");
    assert_eq!(recursion, BTreeSet::from(["f".into()]));
    let loop_targets: BTreeSet<_> = result
        .call_edges
        .iter()
        .filter_map(|edge| {
            let site = program.symbols.call_site_by_id(edge.call_site)?;
            (qualified(program, facts, edge.caller) == "loop" && site.callee_name.as_str() == "f")
                .then(|| (site.span.line, qualified(program, facts, edge.callee)))
        })
        .collect();
    assert_eq!(
        loop_targets,
        BTreeSet::from([(13, "b".into()), (15, "a".into())])
    );
}

#[test]
fn runtime_star_exports_and_type_only_receiver_bindings_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in [
        ("values.ts", "export function f() {}"),
        ("types.ts", "export class Worker { run() {} }"),
        ("barrel.ts", "export type { Worker as f } from './types';\nexport * from './values';"),
        ("gateway.ts", "export * from './barrel';"),
        ("main.ts", "import { f } from './gateway'; import type { f as Worker } from './gateway'; export function main(input: unknown) { f(); const worker: Worker = input; worker.run(); }"),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    assert_eq!(
        edges,
        BTreeSet::from([
            ("main".into(), "f".into()),
            ("main".into(), "Worker.run".into())
        ])
    );
    let gateway = output
        .facts
        .modules
        .iter()
        .find(|module| module.module_key == "gateway.ts")
        .unwrap();
    let exports = output
        .facts
        .exports
        .iter()
        .filter(|export| export.module == gateway.id && export.exported_name == "f")
        .map(|export| (export.symbol_key.as_str(), export.is_type_only))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        exports,
        BTreeSet::from([("ecma:types.ts#Worker", true), ("ecma:values.ts#f", false)])
    );
    let barrel = output.facts.module_by_key["barrel.ts"];
    let positions = output
        .facts
        .exports
        .iter()
        .filter(|export| export.module == barrel && export.exported_name == "f")
        .map(|export| (export.is_type_only, export.span.line))
        .collect::<BTreeSet<_>>();
    assert_eq!(positions, BTreeSet::from([(true, 1), (false, 2)]));
}

#[test]
fn default_values_and_imported_receivers_work_in_earlier_module_initializers() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    for (file, source) in [
        ("index.ts", "export function parent() {}"),
        (
            "sub/child.ts",
            "import { parent } from '..'; export function child() { parent(); }",
        ),
        (
            "z.service.ts",
            r#"
            function handler() {}
            function fieldHandler() {}
            function makeHandler() { return handler; }
            export default makeHandler();
            export class Service {
                run() {}
                static readonly callback = fieldHandler;
            }
            export const service = new Service();
        "#,
        ),
        (
            "a.ts",
            r#"
            import callback, { Service, service } from './z.service';
            import * as services from './z.service';
            callback();
            service.run();
            services.service.run();
            Service.callback();
        "#,
        ),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    for (caller, callee) in [
        ("child", "parent"),
        ("<module>", "makeHandler"),
        ("<module>", "handler"),
        ("<module>", "fieldHandler"),
        ("<module>", "Service.run"),
    ] {
        assert!(
            edges.contains(&(caller.into(), callee.into())),
            "{edges:#?}"
        );
    }
    assert_eq!(edges.len(), 5, "{edges:#?}");
    let consumer = output.facts.module_by_key["a.ts"];
    let calls = output.program.symbols.call_sites.iter().filter(|site| {
        output
            .facts
            .function(site.caller)
            .is_some_and(|function| function.module == consumer)
    });
    assert_eq!(calls.count(), 4);
}

#[test]
fn merged_namespaces_keep_private_cells_and_share_exports() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
        function first() {}
        function second() {}
        namespace N {
            const cb = first;
            export const shared = second;
            export function left() { cb(); }
        }
        namespace N {
            const cb = second;
            export function right() { cb(); }
            export function sharedCall() { shared(); }
        }
    "#,
    )
    .unwrap();
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    assert_eq!(
        edge_names(&output.program, &output.facts),
        BTreeSet::from([
            ("N.left".into(), "first".into()),
            ("N.right".into(), "second".into()),
            ("N.sharedCall".into(), "second".into()),
        ])
    );
}

#[test]
fn switch_bindings_and_logical_assignment_results_reach_call_targets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.js"),
        "\
function handler() {}\n\
let value = handler; (value ||= null)();\n\
switch (0) { case 0: target(); break; case 1: function target() {} }\n\
async function f() {}\n\
function flags() {\n\
    const arrow = async () => {};\n\
    const generator = function* () {};\n\
    const both = async function* () {};\n\
}\n",
    )
    .unwrap();
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    assert_edge(&edges, "<module>", "handler");
    assert_edge(&edges, "<module>", "$closure@3:");
    assert_eq!(edges.len(), 2, "{edges:#?}");
    for (line, expected) in [
        (4, (true, false)),
        (6, (true, false)),
        (7, (false, true)),
        (8, (true, true)),
    ] {
        let info = output
            .facts
            .functions
            .values()
            .find(|function| function.span.line == line)
            .unwrap();
        assert_eq!((info.is_async, info.is_generator), expected, "{info:?}");
    }
}

#[test]
fn callable_actuals_discovered_through_returns_reach_parameters() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
        function handler() {}
        function makeHandler() { return handler; }
        function invoke(cb: () => void) { cb(); }
        export function run() {
            const callback = makeHandler();
            invoke(callback);
            callback();
            invoke(() => handler());
        }
        "#,
    )
    .unwrap();
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    assert_edge(&edges, "invoke", "handler");
    assert_edge(&edges, "invoke", "run$closure@");
    assert!(
        edges.contains(&("run".into(), "handler".into())),
        "{edges:#?}"
    );
}

#[test]
fn merged_namespace_functions_stay_in_their_declaring_body() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"function helper() {}
export namespace N {
    function helper() {}
    export function left() { helper(); }
}
export namespace N {
    export function middle() { helper(); }
}
export namespace N {
    function helper() {}
    export function right() { helper(); }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("use.ts"),
        "import { N } from './main'; export function outside() { N.helper(); }",
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    for (caller, expected) in [
        ("N.left", Some(3)),
        ("N.middle", Some(1)),
        ("N.right", Some(10)),
        ("outside", None),
    ] {
        let matches: Vec<_> = analysis
            .call_edges
            .iter()
            .filter(|edge| output.facts.function(edge.caller).unwrap().qualified_name == caller)
            .map(|edge| output.facts.function(edge.callee).unwrap())
            .collect();
        assert_eq!(matches.len(), 1, "{caller}: {matches:?}");
        if let Some(line) = expected {
            assert_eq!(matches[0].span.line, line, "{caller}: {matches:?}");
            assert_eq!(matches[0].kind, trace_ecma::EcmaFunctionKind::Function);
        } else {
            assert_eq!(matches[0].kind, trace_ecma::EcmaFunctionKind::External);
        }
    }
}

#[test]
fn imported_ambient_namespace_members_resolve_to_declarations() {
    use trace_ecma::EcmaFunctionKind;

    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    let api = dir.path().join("api");
    std::fs::create_dir(&app).unwrap();
    std::fs::create_dir(&api).unwrap();
    std::fs::write(
        api.join("@ohos.router.d.ts"),
        "declare namespace router { function pushUrl(url: string): void; } export default router;",
    )
    .unwrap();
    std::fs::write(
        app.join("declared.ts"),
        "export declare namespace declared { function notify(): void; }",
    )
    .unwrap();
    std::fs::write(
        app.join("util.d.ts"),
        "export namespace util { namespace text { function format(s: string): string; } }",
    )
    .unwrap();
    std::fs::write(
        app.join("main.ts"),
        r#"
        import router from '@ohos.router';
        import { declared } from './declared';
        import { util } from './util';
        export function go() { router.pushUrl('x'); declared.notify(); util.text.format('x'); }
        "#,
    )
    .unwrap();
    let opts = EcmaOptions {
        api_roots: vec![api],
        ..Default::default()
    };
    let (output, analysis) = trace_pipeline::analyze_ecma(&app, &opts, None, None).unwrap();
    let mut targets: Vec<_> = analysis
        .call_edges
        .iter()
        .filter(|edge| output.facts.function(edge.caller).unwrap().name == "go")
        .map(|edge| output.facts.function(edge.callee).unwrap())
        .collect();
    targets.sort_by_key(|target| &target.qualified_name);
    let names: Vec<_> = targets
        .iter()
        .map(|target| target.qualified_name.as_str())
        .collect();
    assert_eq!(
        names,
        ["declared.notify", "router.pushUrl", "util.text.format"]
    );
    for target in targets {
        assert_eq!(target.kind, EcmaFunctionKind::Function);
        assert!(target.is_exported);
        assert!(!output.program.symbols.function(target.fn_id).is_defined);
    }
}

#[test]
fn default_expressions_and_quoted_exports_have_independent_bindings() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("service.ts"),
        r#"
        function first() {}
        function later() {}
        let f = first;
        export default f;
        f = later;
        export { f as live, first as "r\u0075n", first as "" };
    "#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("barrel.ts"),
        r#"export { "run" as 'go', "" } from './service.js';"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("class.ts"),
        "class C { constructor() {} static run() {} } export default C;",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
        import captured, { live, run } from './service.js';
        import { 'go' as alias, '' as empty } from './barrel';
        import C from './class';
        export function snapshot() { captured(); run(); alias(); empty(); }
        export function changing() { live(); }
        export function useClass() { new C(); C.run(); }
    "#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let calls: Vec<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let caller = output.facts.function(edge.caller)?;
            let callee = output.facts.function(edge.callee)?;
            (caller.name == "snapshot").then_some(callee.name.as_str())
        })
        .collect();
    assert_eq!(calls, ["first", "first", "first", "first"]);
    let edges = edge_names(&output.program, &output.facts);
    assert_edge(&edges, "changing", "first");
    assert_edge(&edges, "changing", "later");
    assert_edge(&edges, "useClass", "C.constructor");
    assert_edge(&edges, "useClass", "C.run");
    assert!(output
        .facts
        .exports
        .iter()
        .any(|export| export.exported_name == "run"));
}

#[test]
fn default_exports_keep_instance_class_and_namespace_provenance() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("z.ts", "class Service { run() {} static start() {} } export default Service;"),
        ("instance.ts", "import Service from './z'; const service = new Service(); export default service;"),
        ("instance_alias.ts", "import service from './instance'; const alias = service; export default alias;"),
        ("reexport.ts", "import Service from './z'; export default Service; export type { default as ServiceType } from './z';"),
        ("namespace.ts", "namespace N { export function run() {} } export default N;"),
        ("namespace_alias.ts", "import N from './namespace'; export default N;"),
        ("cycle1.ts", "import value from './cycle2'; export default value;"),
        ("cycle2.ts", "import value from './cycle1'; export default value;"),
        ("a.ts", r#"
            import service from './instance_alias';
            import Service from './reexport';
            import type Declared from './z';
            import type { ServiceType } from './reexport';
            import N from './namespace_alias';
            import cycle from './cycle1';
            service.run();
            export function invoke() { Service.start(); N.run(); }
            export function typed(value: Declared) { value.run(); }
            export function reexported(value: ServiceType) { value.run(); }
            export function unknown() { cycle.run(); }
        "#),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let edges = analysis
        .call_edges
        .iter()
        .filter(|edge| output.program.symbols.function(edge.callee).is_defined)
        .map(|edge| {
            (
                qualified(&output.program, &output.facts, edge.caller),
                qualified(&output.program, &output.facts, edge.callee),
            )
        })
        .collect();
    for (caller, callee) in [
        ("<module>", "Service.run"),
        ("invoke", "Service.start"),
        ("invoke", "N.run"),
        ("typed", "Service.run"),
        ("reexported", "Service.run"),
    ] {
        assert_edge(&edges, caller, callee);
    }
    assert!(analysis.call_edges.iter().any(|edge| {
        let from = output.facts.function(edge.caller).unwrap();
        let to = output.facts.function(edge.callee).unwrap();
        from.name == "unknown" && to.kind == trace_ecma::EcmaFunctionKind::External
    }));
}

#[test]
fn local_classes_are_visible_before_declaration_bodies_are_lowered() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("api.ts"),
        "export class B { static run() {} hit() {} }",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"import { B } from './api';
function outer() {
    function nested() { B.run(); }
    class A { static apply(value: B) { B.run(); value.hit(); } }
    class B { static run() {} hit() {} }
    A.apply(new B()); nested();
}"#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let lines: Vec<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let from = output.facts.function(edge.caller)?;
            let to = output.facts.function(edge.callee)?;
            matches!(from.span.line, 3 | 4).then_some(to.span.line)
        })
        .collect();
    assert_eq!(lines, [5, 5, 5]);
}

#[test]
fn class_expressions_keep_static_and_instance_identity() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
function outer() {
    const C = class Inner { static run() {} static { Inner.run(); } };
    const Alias = C;
    Alias.run();
    const D = class { constructor() {} run() {} };
    new D().run();
    Inner.run();
}
"#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let mut lines: Vec<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let from = output.facts.function(edge.caller)?;
            let to = output.facts.function(edge.callee)?;
            (from.name == "outer" && output.program.symbols.function(edge.callee).is_defined)
                .then_some(to.span.line)
        })
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, [3, 3, 6, 6]);
}

#[test]
fn conflicting_receiver_assignments_do_not_select_the_last_class() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"class A { run() {} }
class B { run() {} }
function go(flag) {
    let x = new A();
    if (flag) x = new B();
    x.run();
    const alias = x;
    alias.run();
}
go(false);
"#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let names: BTreeSet<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let from = output.facts.function(edge.caller)?;
            let to = output.facts.function(edge.callee)?;
            (from.name == "go").then_some(to.qualified_name.as_str())
        })
        .collect();
    assert_eq!(names, BTreeSet::from(["alias.run", "x.run"]));
}

#[test]
fn imported_class_expressions_resolve_before_their_module_is_lowered() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        (
            "z.ts",
            "export const C = class { static start() {} constructor() {} run() {} }; export const Wrapped = (class { static start() {} });",
        ),
        (
            "a.ts",
            "import { C, Wrapped } from './z'; C.start(); Wrapped.start(); new C().run(); export const instance = new C();",
        ),
        (
            "00.ts",
            "import { instance } from './a'; export function useInstance() { instance.run(); }",
        ),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let mut names: Vec<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let target = output.facts.function(edge.callee)?;
            output
                .program
                .symbols
                .function(edge.callee)
                .is_defined
                .then_some(target.name.as_str())
        })
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["constructor", "constructor", "run", "run", "start", "start"]
    );
}

#[test]
fn class_and_namespace_aliases_keep_their_member_targets() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        (
            "z.ts",
            r#"
            export class Service { static start() {} constructor() {} run() {} }
            export default Service;
            export function ready() {}
            "#,
        ),
        (
            "a.ts",
            r#"
            import DefaultService, { Service } from './z';
            import * as ns from './z';
            export const Alias = Service;
            const Again = Alias;
            const DefaultAlias = DefaultService;
            const Api = ns;
            const instance = new Again();
            export function named() { Again.start(); instance.run(); }
            export function fallback() { DefaultAlias.start(); new DefaultAlias().run(); }
            export function namespaced() { Api.ready(); }
            export function local() {
                const LocalService = Service;
                const LocalApi = ns;
                LocalService.start();
                LocalApi.ready();
            }
            "#,
        ),
        (
            "00.ts",
            "import { Alias } from './a'; Alias.start(); new Alias().run(); export function early() { Alias.start(); new Alias().run(); }",
        ),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let targets: BTreeSet<_> = analysis
        .call_edges
        .iter()
        .filter(|edge| output.program.symbols.function(edge.callee).is_defined)
        .map(|edge| {
            let caller = output.facts.function(edge.caller).unwrap();
            let callee = output.facts.function(edge.callee).unwrap();
            (caller.name.as_str(), callee.qualified_name.as_str())
        })
        .collect();
    assert_eq!(
        targets,
        BTreeSet::from([
            ("<module>", "Service.constructor"),
            ("<module>", "Service.run"),
            ("<module>", "Service.start"),
            ("early", "Service.constructor"),
            ("early", "Service.run"),
            ("early", "Service.start"),
            ("fallback", "Service.constructor"),
            ("fallback", "Service.run"),
            ("fallback", "Service.start"),
            ("local", "Service.start"),
            ("local", "ready"),
            ("named", "Service.run"),
            ("named", "Service.start"),
            ("namespaced", "ready"),
        ])
    );
}

#[test]
fn direct_class_expression_construction_uses_its_constructor_and_instance() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"function init() {}
function build() { new (class { constructor() { init(); } run() {} })().run(); }
"#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let names: BTreeSet<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let from = output.facts.function(edge.caller)?;
            let to = output.facts.function(edge.callee)?;
            output
                .program
                .symbols
                .function(edge.callee)
                .is_defined
                .then_some((from.name.as_str(), to.name.as_str()))
        })
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            ("build", "constructor"),
            ("build", "run"),
            ("constructor", "init")
        ])
    );
}

#[test]
fn forwarded_defaults_keep_distinct_type_and_runtime_classes() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("types.ts", "export class Thing { go() {} }"),
        ("values.ts", "export class Thing { go() {} }"),
        ("barrel.ts", "export type { Thing } from './types'; export * from './values';"),
        ("forward.ts", "import { Thing } from './barrel'; export default Thing;"),
        ("relay.ts", "import Thing from './forward'; export default Thing;"),
        ("main.ts", "import Thing from './relay'; import type Declared from './relay'; function runtime() { new Thing().go(); } function typed(x: Declared) { x.go(); }"),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let paths: BTreeSet<_> = analysis
        .call_edges
        .iter()
        .filter_map(|edge| {
            let from = output.facts.function(edge.caller)?;
            let to = output.facts.function(edge.callee)?;
            (to.name == "go").then(|| {
                (
                    from.name.as_str(),
                    output.program.symbols.files[to.span.file.0 as usize]
                        .path
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap(),
                )
            })
        })
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([("runtime", "values.ts"), ("typed", "types.ts")])
    );
}

#[test]
fn escaped_specifiers_resolve_for_imports_and_reexports() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("a.js", "export function run() {}"),
        ("barrel.js", r"export { run } from './\u0061.js';"),
        (
            "b.js",
            r"import { run } from './\u0061.js'; import { run as forwarded } from './b\u0061rrel.js'; function direct() { run(); } function reexported() { forwarded(); }",
        ),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    assert_edge(&edges, "direct", "run");
    assert_edge(&edges, "reexported", "run");
}

#[test]
fn class_bindings_follow_their_lexical_scope() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"class Hidden { static go() {} }
export namespace N {
    class Hidden { static go() {} }
    export function own() { Hidden.go(); }
}
export namespace N { export function other() { Hidden.go(); } }
export function outside() { N.Hidden.go(); }
export function local() {
    class Hidden { static go() { capture(); } static { Hidden.go(); this.go(); } }
    function capture() {}
    Hidden.go();
}
export namespace N {
    class Hidden { static go() {} }
    export function another() { Hidden.go(); }
}
"#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    for (caller, expected) in [
        ("N.own", vec![3]),
        ("N.other", vec![1]),
        ("N.another", vec![14]),
        ("local", vec![9, 9, 9]),
        ("outside", vec![]),
    ] {
        let lines: Vec<_> = analysis
            .call_edges
            .iter()
            .filter_map(|edge| {
                let from = output.facts.function(edge.caller)?;
                let to = output.facts.function(edge.callee)?;
                (from.qualified_name == caller && to.kind == trace_ecma::EcmaFunctionKind::Method)
                    .then_some(to.span.line)
            })
            .collect();
        assert_eq!(lines, expected, "{caller}");
    }
    assert!(analysis.call_edges.iter().any(|edge| {
        let from = output.facts.function(edge.caller).unwrap();
        let to = output.facts.function(edge.callee).unwrap();
        from.name == "go"
            && from.span.line == 9
            && to.kind == trace_ecma::EcmaFunctionKind::Closure
            && to.span.line == 10
    }));
}

#[test]
fn class_evaluation_calls_getters_and_eager_expressions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
        function target() {}
        function init() {}
        function chooseBase() {}
        function chooseName() {}
        class OnlyStatic { static constructor() {} }
        class C {
            static constructor() {}
            constructor() {}
            'run'() {}
            static "go"() {}
            static get f() { return target; }
        }
        function createOnly() { new OnlyStatic(); }
        function createC() { new C().run(); }
        function useStatic() { (C).go(); C.constructor(); }
        function readGetter() { C.f; }
        function callGetter() { C.f(); }
        class Child extends chooseBase() { [chooseName()]() {} }
        function outer() { class Local { static { init(); } } }
    "#,
    )
    .unwrap();
    let (output, analysis) =
        trace_pipeline::analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    for (caller, callee) in [
        ("createC", "C.run"),
        ("useStatic", "C.go"),
        ("readGetter", "C.f"),
        ("callGetter", "C.f"),
        ("callGetter", "target"),
        ("<module>", "chooseBase"),
        ("<module>", "chooseName"),
        ("outer", "init"),
    ] {
        assert_edge(&edges, caller, callee);
    }
    assert!(
        !edges.iter().any(|edge| edge.0 == "createOnly"),
        "{edges:?}"
    );
    for (caller, expected) in [("createC", false), ("useStatic", true)] {
        let constructors: Vec<_> = analysis
            .call_edges
            .iter()
            .filter_map(|edge| {
                let caller_info = output.facts.function(edge.caller)?;
                let callee = output.facts.function(edge.callee)?;
                (caller_info.name == caller && callee.qualified_name == "C.constructor").then_some(
                    output
                        .program
                        .symbols
                        .function(edge.callee)
                        .is_static_member,
                )
            })
            .collect();
        assert_eq!(constructors, [expected]);
    }
}

#[test]
fn namespaces_and_static_class_initializers_run_in_lexical_scope() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        r#"
        namespace N {
            function helper() {}
            export const setUp = helper();
            export namespace Inner {
                function local() {}
                export function run() { helper(); local(); }
            }
        }
        function init() {}
        function register() {}
        class C extends Base<G, H> implements Alpha<I, J>, Beta {
            static f = () => this.helper();
            static helper() {}
            static value = init();
            static { register(); }
        }
        class InterfacesOnly implements Alpha, Beta {}
        C.f();
    "#,
    )
    .unwrap();
    let output = build_program(dir.path(), &EcmaOptions::default()).unwrap();
    let edges = edge_names(&output.program, &output.facts);
    for (caller, callee) in [
        ("<module>", "N.helper"),
        ("N.Inner.run", "N.helper"),
        ("N.Inner.run", "N.Inner.local"),
        ("<module>", "C.f"),
        ("C.f", "C.helper"),
        ("<module>", "init"),
        ("<module>", "register"),
    ] {
        assert!(
            edges.contains(&(caller.to_owned(), callee.to_owned())),
            "{edges:#?}"
        );
    }
    let classes = &output.facts.classes;
    let derived = classes.iter().find(|class| class.name == "C").unwrap();
    assert_eq!(derived.base.as_deref(), Some("Base<G, H>"));
    assert_eq!(derived.implements, ["Alpha<I, J>", "Beta"]);
    let other = classes
        .iter()
        .find(|class| class.name == "InterfacesOnly")
        .unwrap();
    assert_eq!(other.base, None);
    assert_eq!(other.implements, ["Alpha", "Beta"]);
}

#[test]
fn explicit_ecma_roots_and_commented_native_declarations_are_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("build");
    let api_root = dir.path().join("node_modules");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&api_root).unwrap();
    std::fs::write(api_root.join("api.d.ts"), "export function call(): void;").unwrap();
    std::fs::write(
        root.join("native.ets"),
        r#"
        namespace Native {
            export native /* implementation in C++ */ function echo(): number;
            export function invoke(): void { echo(); }
        }
        import { call } from 'api';
        call();
    "#,
    )
    .unwrap();
    let output = build_program(
        &root,
        &EcmaOptions {
            api_roots: vec![api_root],
            ..Default::default()
        },
    )
    .unwrap();
    let facts = &output.facts;
    assert_eq!(facts.modules.len(), 2);
    assert!(facts
        .functions
        .values()
        .any(|f| f.qualified_name == "Native.echo" && f.is_native));
    let edges = edge_names(&output.program, facts);
    assert!(
        edges.contains(&("Native.invoke".into(), "Native.echo".into())),
        "{edges:#?}"
    );
    assert!(
        edges.contains(&("<module>".into(), "call".into())),
        "{edges:#?}"
    );
}
