use std::process::Command;

use rusqlite::Connection;

fn trace() -> Command {
    Command::new(env!("CARGO_BIN_EXE_trace"))
}

#[test]
fn merge_rejects_incomplete_or_conflicting_mixed_options() {
    let dir = tempfile::tempdir().unwrap();
    let incomplete = ["--cxx", "native.db", "--ecma", "ecma.db"];
    let mut complete = incomplete.to_vec();
    complete.extend(["--bundle", "bundle"]);
    for (args, extra, diagnostic) in [
        (
            &incomplete[..],
            &[][..],
            "required arguments were not provided",
        ),
        (
            &["--ecma", "ecma.db"],
            &["native.db"],
            "required arguments were not provided",
        ),
        (&complete, &["-o", "native-out.db"], "cannot be used with"),
        (&complete, &["other.db"], "cannot be used with"),
    ] {
        let output = trace()
            .current_dir(dir.path())
            .arg("merge")
            .args(args)
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn ecma_only_analysis_writes_a_queryable_database() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export function helper(): void {}\nexport function main(): void { helper(); }\n",
    )
    .unwrap();
    let db = dir.path().join("ecma.db");
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "ecma", "-o"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "trace analyze failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let conn = Connection::open(db).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM modules", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert!(
        conn.query_row("SELECT COUNT(*) FROM functions", [], |row| row
            .get::<_, i64>(0))
            .unwrap()
            >= 2
    );
    assert!(
        conn.query_row("SELECT COUNT(*) FROM call_edges", [], |row| row
            .get::<_, i64>(0))
            .unwrap()
            >= 1
    );
}

#[test]
fn ecma_recovers_invalid_utf8_and_honors_local_input_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let external_api = dir.path().join("api");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&external_api).unwrap();
    std::fs::write(
        project.join("legacy.js"),
        b"const label = '\xe9';\nexport function legacy() {}\n",
    )
    .unwrap();
    std::fs::write(
        project.join("main.ts"),
        "import { legacy } from './legacy.js'; export function run() { legacy(); }",
    )
    .unwrap();
    std::fs::write(project.join("native.cpp"), "void native() {}\n").unwrap();
    std::fs::write(
        external_api.join("types.ts"),
        "export function external() {}\n",
    )
    .unwrap();

    let db = dir.path().join("trace.db");
    let output = trace()
        .arg("analyze")
        .arg(&project)
        .args(["--languages", "ecma", "--require-local-inputs", "-o"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = Connection::open(db).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM diagnostics WHERE message LIKE 'invalid UTF-8%' AND line=1",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(conn.query_row("SELECT count(*) FROM call_edges e JOIN functions f ON f.id=e.callee_fn_id WHERE f.qualified_name='legacy' AND f.is_defined=1", [], |row| row.get::<_, u32>(0)).unwrap(), 1);
    for languages in ["ecma", "all"] {
        let output = trace()
            .arg("analyze")
            .arg(&project)
            .args([
                "--languages",
                languages,
                "--require-local-inputs",
                "--ecma-api-root",
            ])
            .arg(&external_api)
            .arg("--bundle")
            .arg(dir.path().join("rejected"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("ECMA API root is outside the target tree"));
    }
}

#[test]
fn mixed_analysis_writes_a_three_database_bundle() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.c"),
        "int helper(void) { return 1; }\nint main(void) { return helper(); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export function ecmaMain(): void {}\n",
    )
    .unwrap();
    let bundle = dir.path().join("bundle");
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "cxx,ecma", "--bundle"])
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "trace analyze failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(bundle.join("trace.meta.db").is_file());
    assert!(bundle.join("trace.cxx.db").is_file());
    assert!(bundle.join("trace.ecma.db").is_file());

    let meta = Connection::open(bundle.join("trace.meta.db")).unwrap();
    assert_eq!(
        meta.query_row("SELECT COUNT(*) FROM databases", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    let cxx = Connection::open(bundle.join("trace.cxx.db")).unwrap();
    assert!(
        cxx.query_row("SELECT COUNT(*) FROM functions", [], |row| row
            .get::<_, i64>(0))
            .unwrap()
            >= 2
    );
    let ecma = Connection::open(bundle.join("trace.ecma.db")).unwrap();
    assert_eq!(
        ecma.query_row("SELECT COUNT(*) FROM modules", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn ecma_catalog_records_api_imports_and_preserves_native_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let sdk = dir.path().join("api");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&sdk).unwrap();
    std::fs::write(
        sdk.join("@ohos.router.d.ts"),
        "export declare function push(path: string): void;
export interface Options {}
",
    )
    .unwrap();
    std::fs::write(
        project.join("main.ets"),
        r#"
        import { push, type Options } from '@ohos.router';
        export native function nativeCall(): void;
        function native() {}
        class Service {
            native run(): void;
        }
        function main() {
            native();
            nativeCall();
            push('route');
            new Service().run();
        }
    "#,
    )
    .unwrap();
    let db = dir.path().join("ecma.db");
    let run = || {
        trace()
            .arg("analyze")
            .arg(&project)
            .args(["--languages", "ecma", "--ecma-api-root"])
            .arg(&sdk)
            .arg("-o")
            .arg(&db)
            .output()
            .unwrap()
    };
    let output = run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = Connection::open(&db).unwrap();
    assert_eq!(conn.query_row(
        "SELECT COUNT(*) FROM imports i JOIN modules m ON i.resolved_module_id=m.id WHERE m.is_external=1",
        [], |row| row.get::<_, i64>(0)
    ).unwrap(), 2);
    assert_eq!(
        conn.query_row("SELECT SUM(is_type_only) FROM imports", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM functions WHERE is_native AND name IN ('nativeCall', 'run')",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM call_edges e JOIN functions f ON f.id=e.callee_fn_id WHERE name='native' AND NOT is_native AND is_defined", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM call_edges e JOIN functions f ON f.id=e.callee_fn_id WHERE name='push' AND kind != 'external'", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
    let identity = trace_db::database_identity(&conn).unwrap();
    drop(conn);
    let output = run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        trace_db::database_identity(&Connection::open(db).unwrap()).unwrap(),
        identity
    );
}

#[test]
fn ani_bundle_connects_an_arkts_call_to_cpp_and_records_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/ani_bridge");
    let output = trace()
        .arg("analyze")
        .arg(source)
        .args(["--languages", "cxx,ecma", "--link-ani", "--bundle"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let conn = Connection::open(dir.path().join("trace.meta.db")).unwrap();
    conn.execute(
        "ATTACH DATABASE ?1 AS arkts",
        [dir.path().join("trace.ecma.db").to_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "ATTACH DATABASE ?1 AS cpp",
        [dir.path().join("trace.cxx.db").to_str().unwrap()],
    )
    .unwrap();
    let path: (String, String, String, String) = conn.query_row(
        "SELECT entry.qualified_name, native.qualified_name, impl.name, helper.name
         FROM language_bridges b
         JOIN arkts.functions native ON native.id = b.caller_fn_id AND native.symbol_key = b.caller_symbol_key
         JOIN arkts.call_edges incoming ON incoming.callee_fn_id = native.id
         JOIN arkts.functions entry ON entry.id = incoming.caller_fn_id
         JOIN cpp.raw_functions impl ON impl.id = b.callee_fn_id
         JOIN cpp.raw_call_edges outgoing ON outgoing.caller_fn_id = impl.id
         JOIN cpp.raw_functions helper ON helper.id = outgoing.callee_fn_id
         WHERE b.kind = 'ani' AND b.resolution = 'language_bridge' AND b.call_site_id = ?1",
        [trace_ir::SYNTHETIC_CALL_SITE.0],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(
        path,
        (
            "demo.run".into(),
            "demo.nativeEcho".into(),
            "Echo".into(),
            "adjust".into()
        )
    );
    let provenance: (String, String, String, u32) = conn
        .query_row(
            "SELECT file_path, owner, signature, line FROM bridge_sites",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert!(provenance.0.ends_with("native.cpp"));
    assert_eq!(
        (&*provenance.1, &*provenance.2, provenance.3),
        ("demo", "i:i", 34)
    );

    let inspect = |args: &[&str]| {
        trace()
            .arg("inspect")
            .arg(dir.path().join("trace.meta.db"))
            .arg("callgraph")
            .args(args)
            .output()
            .unwrap()
    };
    for (file, line, direction, nodes, raw) in [
        (
            "demo.ets",
            "5",
            "down",
            ["run", "nativeEcho", "Echo", "adjust"],
            &[][..],
        ),
        (
            "native.cpp",
            "22",
            "up",
            ["adjust", "Echo", "nativeEcho", "run"],
            &["--show-lambdas"][..],
        ),
    ] {
        let mut args = vec![
            "--file",
            file,
            "--line",
            line,
            "--direction",
            direction,
            "--format",
            "json",
        ];
        args.extend(raw);
        let out = inspect(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let graph: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let graph_nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(graph_nodes.len(), nodes.len());
        for (node, name) in graph_nodes.iter().zip(nodes) {
            assert!(
                node["label"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{name} (")),
                "{graph}"
            );
        }
        let edges = graph["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 3);
        for (edge, pair) in edges.iter().zip(graph_nodes.windows(2)) {
            assert_eq!(edge["from"], pair[0]["id"]);
            assert_eq!(edge["to"], pair[1]["id"]);
        }
        assert_eq!(edges[1]["label"], "ani");
        assert_eq!(edges[1]["site"], "native.cpp:34");
    }
    let limited = inspect(&[
        "--file", "demo.ets", "--line", "5", "--depth", "1", "--format", "json",
    ]);
    assert!(
        limited.status.success(),
        "{}",
        String::from_utf8_lossy(&limited.stderr)
    );
    let graph: serde_json::Value = serde_json::from_slice(&limited.stdout).unwrap();
    assert_eq!(graph["truncated"], true);
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 2);

    let meta_path = dir.path().join("trace.meta.db");
    let catalog = Connection::open(&meta_path).unwrap();
    let bundled = trace_db::bundle_call_graph(
        &catalog,
        &meta_path,
        "demo.ets",
        5,
        trace_db::Direction::Down,
        3,
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(bundled.start.id, 0);
    assert!(bundled.graph.nodes.contains_key(&bundled.start.id));
    assert_eq!(bundled.graph.order.first(), Some(&(bundled.start.id, 0)));
    drop(catalog);

    conn.execute(
        "UPDATE arkts.analysis_run SET options_json = 'not json'",
        [],
    )
    .unwrap();
    let tolerant = inspect(&["--file", "demo.ets", "--line", "5", "--format", "json"]);
    assert!(
        tolerant.status.success(),
        "{}",
        String::from_utf8_lossy(&tolerant.stderr)
    );

    conn.execute(
        "UPDATE databases SET content_digest = zeroblob(32) WHERE language = 'cxx'",
        [],
    )
    .unwrap();
    let mismatch = inspect(&["--file", "demo.ets", "--line", "5"]);
    assert!(!mismatch.status.success());
    assert!(
        String::from_utf8_lossy(&mismatch.stderr).contains("does not match its catalog identity")
    );
}

#[test]
fn ani_namespace_descriptor_bundle_matches_offline_relink_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    std::fs::create_dir(&source).unwrap();
    for (name, contents) in [
        (
            "builder.h",
            include_str!("../../../../tests/fixtures/ani_namespace_descriptor/builder.h"),
        ),
        (
            "demo.ets",
            include_str!("../../../../tests/fixtures/ani_namespace_descriptor/demo.ets"),
        ),
        (
            "native.cpp",
            include_str!("../../../../tests/fixtures/ani_namespace_descriptor/native.cpp"),
        ),
    ] {
        std::fs::write(source.join(name), contents).unwrap();
    }
    let run = |command: &mut Command| {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let mixed = dir.path().join("mixed");
    run(trace()
        .arg("analyze")
        .arg(&source)
        .arg("--ecma-all")
        .arg("--bundle")
        .arg(&mixed));
    let cxx = dir.path().join("cxx.db");
    run(trace()
        .arg("analyze")
        .arg(&source)
        .arg("--emit-bridge-facts")
        .arg("-o")
        .arg(&cxx));
    let ecma = dir.path().join("ecma.db");
    run(trace()
        .arg("analyze")
        .arg(&source)
        .args(["--languages", "ecma", "--emit-bridge-facts", "-o"])
        .arg(&ecma));
    std::fs::rename(&source, dir.path().join("hidden")).unwrap();
    let offline = dir.path().join("offline");
    run(trace()
        .arg("merge")
        .arg("--cxx")
        .arg(&cxx)
        .arg("--ecma")
        .arg(&ecma)
        .arg("--bundle")
        .arg(&offline));
    let rows = |bundle: &std::path::Path| {
        let db = Connection::open(bundle.join("trace.meta.db")).unwrap();
        let rows = db
            .prepare(
                "SELECT b.kind, b.caller_symbol_key, b.callee_symbol_key, s.owner,
                        s.file_path, s.line, s.col, s.signature
                 FROM language_bridges b JOIN bridge_sites s ON s.bridge_id=b.id
                 ORDER BY s.line",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, u32>(5)?,
                    row.get::<_, u32>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    };
    let mixed_rows = rows(&mixed);
    assert_eq!(mixed_rows, rows(&offline));
    assert_eq!(mixed_rows.len(), 4, "{mixed_rows:?}");
    for (index, (member, native, signature)) in [
        (
            "get",
            "ANI_GetWithCallback",
            Some("C{std.core.String}C{std.core.Function2}C{std.core.Options}:"),
        ),
        (
            "get",
            "ANI_GetWithPromise",
            Some("C{std.core.String}C{std.core.Options}:"),
        ),
        ("getSync", "ANI_GetSync", None),
        ("getSyncWithUniqueId", "ANI_GetSyncWithUniqueId", None),
    ]
    .into_iter()
    .enumerate()
    {
        let (kind, caller, callee, owner, path, line, col, got_signature) = &mixed_rows[index];
        assert_eq!(kind, "ani");
        assert!(caller.contains(&format!("#demo.{member}")), "{caller}");
        assert!(callee.ends_with(&format!("#{native}@")), "{callee}");
        assert_eq!(owner, "demo");
        assert!(path.ends_with("native.cpp"));
        assert_eq!(
            (*line, *col, got_signature.as_deref()),
            (41 + index as u32, 9, signature)
        );
    }
}

#[test]
fn ani_requires_an_active_binding_with_a_unique_owner_and_implementation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("src");
    let bundle = dir.path().join("bundle");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("demo.ets"),
        include_str!("../../../../tests/fixtures/ani_bridge/demo.ets"),
    )
    .unwrap();
    let source = include_str!("../../../../tests/fixtures/ani_bridge/native.cpp")
        .replace(
            "int RegisterDemo(ani_env *env) {",
            r#"constexpr const char *OWNER = "demo";
int RegisterDemo(ani_env *env) {"#,
        )
        .replace(r#"FindNamespace("demo","#, "FindNamespace(OWNER,");
    let other = r#"
        static int Other(ani_env *, int value) { return value; }
        int RegisterOther(ani_env *env) {
            ani_namespace *ns = nullptr;
            env->FindNamespace("other", &ns);
            NativeTable functions = {
                ani_native_function{"nativeEcho", "i:i", reinterpret_cast<void *>(Other)},
            };
            return env->Namespace_BindNativeFunctions(ns, functions.data(), functions.size());
        }
    "#;
    let conflict = other
        .replace(r#""other""#, r#""demo""#)
        .replace("RegisterOther", "RegisterConflict");
    let run = |active| {
        std::fs::write(
            root.join("native.cpp"),
            format!(
                "{source}
{other}
#if {active}
{conflict}
#endif
"
            ),
        )
        .unwrap();
        let output = trace()
            .arg("analyze")
            .arg(&root)
            .args(["--languages", "cxx,ecma", "--link-ani", "--bundle"])
            .arg(&bundle)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let conn = Connection::open(bundle.join("trace.meta.db")).unwrap();
        conn.query_row(
            "SELECT (SELECT COUNT(*) FROM language_bridges),
                    (SELECT COUNT(*) FROM bridge_diagnostics WHERE message LIKE 'conflicting ANI registrations%')",
            [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ).unwrap()
    };
    assert_eq!(run(0), (1, 0));
    assert_eq!(run(1), (0, 1));
}

#[test]
fn ani_uses_the_configured_registration_scope_and_handle() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("demo.ets"),
        include_str!("../../../../tests/fixtures/ani_bridge/demo.ets"),
    )
    .unwrap();
    let base = include_str!("../../../../tests/fixtures/ani_bridge/native.cpp");
    let run = |before_table: &str, before_bind: &str, define: Option<&str>| {
        let cpp = base
            .replace(
                "    NativeTable functions",
                &format!("{before_table}    NativeTable functions"),
            )
            .replace(
                "    return env->Namespace_Bind",
                &format!("{before_bind}\n    return env->Namespace_Bind"),
            );
        std::fs::write(source.join("native.cpp"), cpp).unwrap();
        let bundle = dir.path().join("bundle");
        let mut command = trace();
        command
            .arg("analyze")
            .arg(&source)
            .args(["--languages", "all", "--link-ani", "--bundle"])
            .arg(&bundle);
        if let Some(define) = define {
            command.args(["-D", define]);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let db = Connection::open(bundle.join("trace.meta.db")).unwrap();
        db.query_row("SELECT count(*) FROM language_bridges", [], |row| {
            row.get::<_, u32>(0)
        })
        .unwrap()
    };
    assert_eq!(run("    auto Echo = &adjust;\n", "", None), 0);
    assert_eq!(
        run(
            "",
            r#"    ani_env *other = env; other->FindNamespace("other", &ns);"#,
            None
        ),
        0
    );
    let write = "#if CHANGE_BINDING\n    functions.item.address = nullptr;\n#endif";
    assert_eq!(run("", write, None), 1);
    assert_eq!(
        run(
            "    /* comment\n       ending on the declaration line */ ",
            write,
            None
        ),
        1
    );
    assert_eq!(run("", write, Some("CHANGE_BINDING=1")), 0);
    std::fs::write(
        source.join("compile_commands.json"),
        serde_json::to_vec(&serde_json::json!([{
            "directory": source,
            "file": "native.cpp",
            "arguments": ["clang++", "-DCHANGE_BINDING=1", "-c", "native.cpp"]
        }]))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(run("", write, None), 0);
}

#[test]
fn mixed_bundle_links_ani_and_napi_with_registration_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("bundle");
    for (name, source) in [
        (
            "demo.ets",
            include_str!("../../../../tests/fixtures/ani_bridge/demo.ets"),
        ),
        (
            "ani.cpp",
            include_str!("../../../../tests/fixtures/ani_bridge/native.cpp"),
        ),
        (
            "napi.js",
            include_str!("../../../../tests/fixtures/napi_bridge/demo.js"),
        ),
        (
            "napi.cpp",
            include_str!("../../../../tests/fixtures/napi_bridge/native.cpp"),
        ),
        (
            "napi_impl.cpp",
            "struct napi_module;\n\
             struct napi_property_descriptor;\n\
             void napi_module_register(napi_module *) {}\n\
             int napi_define_properties(void *, void *, unsigned, const napi_property_descriptor *) { return 0; }\n",
        ),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    for flags in [
        &["--languages", "all", "--link-ani", "--link-napi"][..],
        &["--ecma-all", "--languages", "all", "--link-ani"][..],
        &["--ecma-all"][..],
    ] {
        let output = trace()
            .arg("analyze")
            .arg(dir.path())
            .args(flags)
            .arg("--bundle")
            .arg(&bundle)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let db = Connection::open(bundle.join("trace.meta.db")).unwrap();
    for (file, alias) in [("trace.ecma.db", "ecma"), ("trace.cxx.db", "cpp")] {
        db.execute(
            &format!("ATTACH ?1 AS {alias}"),
            [bundle.join(file).to_str().unwrap()],
        )
        .unwrap();
    }
    let passes: String = db
        .query_row(
            "SELECT json_extract(options_json, '$.bridge_passes') FROM analysis_run",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(passes, r#"["ani","napi"]"#);
    let mut stmt = db
        .prepare(
            "SELECT f.name, target.name, s.owner, s.file_path, s.line
         FROM language_bridges b
         JOIN ecma.functions f ON f.id=b.caller_fn_id
         JOIN cpp.raw_functions target ON target.id=b.callee_fn_id
         JOIN bridge_sites s ON s.bridge_id=b.id
         WHERE b.kind='napi' AND b.resolution='language_bridge' AND b.call_site_id=4294967295
         AND EXISTS (SELECT 1 FROM ecma.call_edges e WHERE e.callee_fn_id=f.id)
         ORDER BY f.name",
        )
        .unwrap();
    let rows: Vec<(String, String, u32)> = stmt
        .query_map([], |row| {
            let owner: String = row.get(2)?;
            let path: String = row.get(3)?;
            assert_eq!(owner, "trace_demo");
            assert!(std::path::Path::new(&path).ends_with("napi.cpp"));
            Ok((row.get(0)?, row.get(1)?, row.get(4)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (
                "@ohos.trace_demo#default.echo".into(),
                "demo::Echo".into(),
                46
            ),
            ("@ohos.trace_demo#echo".into(), "demo::Echo".into(), 46),
            ("@ohos.trace_demo#ping".into(), "demo::Ping".into(), 37),
        ]
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM language_bridges WHERE kind='ani'",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM bridge_diagnostics", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
    drop(stmt);
    drop(db);
    let snapshot = || {
        ["trace.meta.db", "trace.cxx.db", "trace.ecma.db"]
            .map(|name| std::fs::read(bundle.join(name)).unwrap())
    };
    let before = snapshot();
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "ecma", "--bundle"])
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("bundle members would change"));
    assert_eq!(snapshot(), before);
}

#[test]
fn runtime_bridge_facts_link_independent_snapshots_after_sources_move() {
    check_runtime_snapshots(false);
}

#[test]
fn missing_node_header_preserves_modeled_registration_offline() {
    check_runtime_snapshots(true);
}

fn check_runtime_snapshots(model: bool) {
    let dir = tempfile::tempdir().unwrap();
    let sources = dir.path().join("src");
    let native = sources.join("native");
    let managed = sources.join("managed");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::create_dir_all(&managed).unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/runtime_bridge_facts");
    let mut source = std::fs::read_to_string(fixture.join("native/runtime.cpp")).unwrap();
    if model {
        source.truncate(
            source
                .find("extern \"C\" napi_value napi_register_module_v1")
                .unwrap(),
        );
        source.push_str("#include <node_api.h>\nNAPI_MODULE(IGNORED, Init)\n");
    }
    std::fs::write(native.join("runtime.cpp"), &source).unwrap();
    for filename in ["Intl.ats", "use.ets", "load.ts"] {
        std::fs::copy(
            fixture.join("managed").join(filename),
            managed.join(filename),
        )
        .unwrap();
    }
    let compile = sources.join("compile_commands.json");
    std::fs::write(
        &compile,
        serde_json::json!([{
            "directory": native,
            "file": "runtime.cpp",
            "arguments": ["c++", "-std=c++17", "-c", "runtime.cpp", "-o", "runtime.o"],
        }, {
            "directory": native,
            "arguments": ["c++", "-shared", "runtime.o", "-o", "libets_interop_js_napi.so"],
        }])
        .to_string(),
    )
    .unwrap();

    let run = |cmd: &mut std::process::Command| {
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let mixed = dir.path().join("mixed");
    run(trace()
        .arg("analyze")
        .arg(&sources)
        .arg("--ecma-all")
        .arg("--bundle")
        .arg(&mixed));
    let cxx_db = dir.path().join("cxx.db");
    run(trace()
        .arg("analyze")
        .arg(&native)
        .arg("--compile-commands")
        .arg(&compile)
        .arg("--emit-bridge-facts")
        .arg("-o")
        .arg(&cxx_db));
    let ecma_db = dir.path().join("ecma.db");
    run(trace()
        .arg("analyze")
        .arg(&managed)
        .args(["--languages", "ecma", "--emit-bridge-facts", "-o"])
        .arg(&ecma_db));
    let ecma = Connection::open(&ecma_db).unwrap();
    assert_eq!(
        ecma.query_row(
            "SELECT count(*) FROM imports WHERE resolved_module_id IS NOT NULL",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        ecma.query_row(
            "SELECT count(*) FROM diagnostics WHERE message LIKE 'ECMA parser recovered%'",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        0
    );
    drop(ecma);

    std::fs::rename(&sources, dir.path().join("src-hidden")).unwrap();
    let swapped = dir.path().join("swapped");
    let invalid = trace()
        .args(["merge", "--cxx"])
        .arg(&ecma_db)
        .arg("--ecma")
        .arg(&cxx_db)
        .arg("--bundle")
        .arg(&swapped)
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("read native bridge facts"));
    assert!(!swapped.exists());
    let offline = dir.path().join("offline");
    run(trace()
        .arg("merge")
        .arg("--cxx")
        .arg(&cxx_db)
        .arg("--ecma")
        .arg(&ecma_db)
        .arg("--bundle")
        .arg(&offline));

    let bridges = |bundle: &std::path::Path| {
        let catalog = Connection::open(bundle.join("trace.meta.db")).unwrap();
        catalog
            .execute(
                "ATTACH ?1 AS cxx",
                [bundle.join("trace.cxx.db").to_str().unwrap()],
            )
            .unwrap();
        catalog
            .execute(
                "ATTACH ?1 AS ecma",
                [bundle.join("trace.ecma.db").to_str().unwrap()],
            )
            .unwrap();
        let modeled: Vec<String> = catalog
            .prepare(
                "SELECT message FROM bridge_diagnostics WHERE message LIKE '%node-module-v1:%'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(modeled.len(), usize::from(model));
        if model {
            assert!(
                modeled[0].contains(&format!("runtime.cpp:{}:", source.lines().count())),
                "{modeled:?}"
            );
            let line: usize = catalog
                .query_row(
                    "SELECT line FROM bridge_sites WHERE owner='ets_interop_js_napi'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(source
                .lines()
                .nth(line - 1)
                .unwrap()
                .contains("createRuntime"));
        }
        let mut query = catalog
            .prepare(
                "SELECT b.kind, f.qualified_name, t.name, s.owner, s.signature
             FROM language_bridges b JOIN bridge_sites s ON s.bridge_id=b.id
             JOIN ecma.functions f ON f.id=b.caller_fn_id
             JOIN cxx.raw_functions t ON t.id=b.callee_fn_id
             ORDER BY b.kind, f.qualified_name",
            )
            .unwrap();
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let incoming: Vec<String> = catalog.prepare(
            "SELECT f.name FROM language_bridges b JOIN ecma.call_edges e ON e.callee_fn_id=b.caller_fn_id
             JOIN ecma.functions f ON f.id=e.caller_fn_id WHERE b.kind='napi' ORDER BY f.name",
        ).unwrap().query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(incoming, ["runNapi"]);
        rows
    };
    let actual = bridges(&offline);
    assert_eq!(actual, bridges(&mixed));
    let inspect = |bundle: &std::path::Path| {
        let output = trace()
            .arg("inspect")
            .arg(bundle.join("trace.meta.db"))
            .args([
                "callgraph",
                "--file",
                "load.ts",
                "--line",
                "3",
                "--format",
                "mermaid",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let graph = inspect(&offline);
    assert_eq!(graph, inspect(&mixed));
    assert!(graph.contains("napi (runtime.cpp:"), "{graph}");
    assert!(
        graph.contains("CreateRuntimeViaAni (cxx runtime.cpp:"),
        "{graph}"
    );
    assert_eq!(
        actual,
        [
            (
                "ani".into(),
                "Intl.DisplayNames.ofNative".into(),
                "DisplayName".into(),
                "std.core.Intl.DisplayNames".into(),
                Some("i:i".into())
            ),
            (
                "ani".into(),
                "nativeTestFunction".into(),
                "NativeTestFunc".into(),
                "std.core.Intl".into(),
                Some("l:l".into())
            ),
            (
                "napi".into(),
                "@ohos.ets_interop_js_napi#createRuntime".into(),
                "CreateRuntimeViaAni".into(),
                "ets_interop_js_napi".into(),
                None
            ),
        ]
    );
}

#[test]
fn ecma_registered_bodies_see_later_module_initializers() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        "import {instance} from './z'; export function run() { instance.test(); }",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("z.ts"),
        "class Worker { test() {} } export let instance; instance = new Worker();",
    )
    .unwrap();
    let db = dir.path().join("ecma.db");
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "ecma", "-o"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = Connection::open(db).unwrap();
    let callee: String = conn
        .query_row(
            "SELECT callee.qualified_name FROM call_edges e
         JOIN functions caller ON caller.id=e.caller_fn_id
         JOIN functions callee ON callee.id=e.callee_fn_id
         WHERE caller.name='run'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(callee, "Worker.test");
}

fn inspect_callgraph_json(db: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let output = trace()
        .arg("inspect")
        .arg(db)
        .arg("callgraph")
        .args(args)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct CallgraphEdge {
    from: String,
    to: String,
    label: String,
    site: String,
}

fn callgraph_shape(graph: &serde_json::Value) -> (Vec<String>, Vec<CallgraphEdge>) {
    let label = |node: &serde_json::Value| -> String {
        node["label"]
            .as_str()
            .unwrap()
            .split(" (")
            .next()
            .unwrap()
            .to_owned()
    };
    let nodes: Vec<String> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(label)
        .collect();
    let name = |id: &serde_json::Value| -> String {
        let node = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| &node["id"] == id)
            .unwrap();
        label(node)
    };
    let edges = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| CallgraphEdge {
            from: name(&edge["from"]),
            to: name(&edge["to"]),
            label: edge["label"].as_str().unwrap().to_owned(),
            site: edge["site"].as_str().unwrap().to_owned(),
        })
        .collect();
    (nodes, edges)
}

#[test]
fn bundle_callgraph_matches_member_projection_order_and_dedup() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.cpp"),
        include_str!("../../../../tests/fixtures/lambda_call_view/main.cpp"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export function main(): void {}\n",
    )
    .unwrap();
    let bundle = dir.path().join("bundle");
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "cxx,ecma", "--bundle"])
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = {
        let conn = Connection::open(bundle.join("trace.cxx.db")).unwrap();
        conn.query_row("SELECT line_start FROM functions WHERE name='A'", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let line = line.to_string();
    let args = [
        "--file",
        "main.cpp",
        "--line",
        line.as_str(),
        "--depth",
        "1",
        "--direction",
        "down",
    ];
    let member = inspect_callgraph_json(&bundle.join("trace.cxx.db"), &args);
    let bundled = inspect_callgraph_json(&bundle.join("trace.meta.db"), &args);
    assert_eq!(callgraph_shape(&bundled), callgraph_shape(&member));
    assert_eq!(callgraph_shape(&bundled).0, ["A", "B", "C"]);
}

#[test]
fn bundle_callgraph_shares_projected_unresolved_leaves_across_callers() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.cpp"),
        "void (*unknown_ptr)();\n\
         void (*g_cb)();\n\
         void A() { g_cb(); }\n\
         void B() { g_cb(); }\n\
         void Install() {\n\
             g_cb = [] { unknown_ptr(); };\n\
         }\n\
         void main_entry() { A(); B(); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export function main(): void {}\n",
    )
    .unwrap();
    let bundle = dir.path().join("bundle");
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "cxx,ecma", "--bundle"])
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = {
        let conn = Connection::open(bundle.join("trace.cxx.db")).unwrap();
        conn.query_row(
            "SELECT line_start FROM functions WHERE name='main_entry'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let line = line.to_string();
    let args = [
        "--file",
        "main.cpp",
        "--line",
        line.as_str(),
        "--depth",
        "2",
        "--direction",
        "down",
    ];
    let member = inspect_callgraph_json(&bundle.join("trace.cxx.db"), &args);
    let bundled = inspect_callgraph_json(&bundle.join("trace.meta.db"), &args);
    assert_eq!(callgraph_shape(&bundled), callgraph_shape(&member));
    assert_eq!(
        callgraph_shape(&bundled).0,
        ["main_entry", "A", "B", "unknown_ptr"]
    );
}

#[test]
fn bundle_callgraph_labels_unresolved_leaves_with_member_language() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.cpp"),
        "void (*unknown_ptr)();\nvoid start_native() { unknown_ptr(); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.ts"),
        "export function start_managed(): void {\n  let f: number = 1;\n  f();\n}\n",
    )
    .unwrap();
    let bundle = dir.path().join("bundle");
    let output = trace()
        .arg("analyze")
        .arg(dir.path())
        .args(["--languages", "cxx,ecma", "--bundle"])
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let native_line = {
        let conn = Connection::open(bundle.join("trace.cxx.db")).unwrap();
        conn.query_row(
            "SELECT line_start FROM functions WHERE name='start_native'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        .to_string()
    };
    let managed_line = {
        let conn = Connection::open(bundle.join("trace.ecma.db")).unwrap();
        conn.query_row(
            "SELECT line_start + 1 FROM functions WHERE name='start_managed'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        .to_string()
    };
    let native = inspect_callgraph_json(
        &bundle.join("trace.meta.db"),
        &[
            "--file",
            "main.cpp",
            "--line",
            &native_line,
            "--depth",
            "1",
            "--direction",
            "down",
        ],
    );
    let managed = inspect_callgraph_json(
        &bundle.join("trace.meta.db"),
        &[
            "--file",
            "main.ts",
            "--line",
            &managed_line,
            "--depth",
            "1",
            "--direction",
            "down",
        ],
    );
    let detail = |graph: &serde_json::Value, label: &str| -> String {
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| {
                node["label"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{label} ("))
            })
            .unwrap()["detail"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(detail(&native, "unknown_ptr"), "cxx [unresolved]");
    assert_eq!(detail(&managed, "f"), "ecma [unresolved]");
}
