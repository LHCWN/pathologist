use rusqlite::Connection;
use std::fs;
use std::process::Command;
use tempfile::tempdir;
use trace_merge::{merge_databases, MergeOptions, WarningKind};

fn trace_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trace-merge")
}

fn trace_cli_bin() -> std::path::PathBuf {
    static BIN: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        // Let cargo decide whether `trace` is fresh and where it lives: the
        // compiler-artifact message carries the executable path, so this works
        // for any target dir, profile or `--target` layout.
        let release = std::path::Path::new(env!("CARGO_BIN_EXE_trace-merge"))
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "release");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args([
            "build",
            "-q",
            "-p",
            "trace-cli",
            "--bin",
            "trace",
            "--message-format=json",
        ]);
        if release {
            cmd.arg("--release");
        }
        let output = cmd.output().expect("failed to run cargo build");
        assert!(
            output.status.success(),
            "failed to build trace-cli:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|msg| msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "trace")
            .and_then(|msg| msg["executable"].as_str().map(std::path::PathBuf::from))
            .expect("cargo reported no `trace` executable")
    })
    .clone()
}

/// `trace analyze repo -o db` with the workspace's own CLI.
fn analyze_repo(repo: &std::path::Path, db: &std::path::Path) {
    let status = Command::new(trace_cli_bin())
        .args([
            "analyze",
            repo.to_str().unwrap(),
            "-o",
            db.to_str().unwrap(),
        ])
        .status()
        .expect("failed to run trace analyze");
    assert!(status.success(), "trace analyze {}", repo.display());
}

#[test]
fn merged_database_exposes_lambda_free_public_relations() {
    let tmp = tempdir().unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/lambda_call_view");
    let input = tmp.path().join("input.db");
    analyze_repo(&fixture, &input);
    let output = tmp.path().join("merged.db");
    merge_databases(
        &[input],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(&output).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM call_edges e \
         JOIN functions caller ON caller.id=e.caller_fn_id \
         JOIN functions callee ON callee.id=e.callee_fn_id \
         WHERE caller.name='OHOS::UIAbilityThread::ScheduleAbilityTransaction' \
           AND callee.name='OHOS::UIAbilityThread::HandleAbilityTransaction'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert!(trace_db::table_exists(&conn, "lambda_unresolved_calls").unwrap());
    let lambdas: i64 = conn
        .query_row(
            "SELECT count(*) FROM raw_functions WHERE instr(name,'::$lambda')>0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(lambdas > 0);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM functions WHERE instr(name,'::$lambda')>0",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
    let projected_ids = |conn: &Connection| -> Vec<i64> {
        conn.prepare("SELECT id FROM call_edges ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let ids = projected_ids(&conn);
    let output_again = tmp.path().join("merged-again.db");
    merge_databases(
        &[output],
        &MergeOptions {
            output: output_again.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let again = Connection::open(&output_again).unwrap();
    assert_eq!(
        again
            .query_row(
                "SELECT count(*) FROM raw_functions WHERE instr(name,'::$lambda')>0",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        lambdas
    );
    assert_eq!(
        projected_ids(&again),
        ids,
        "re-merging consumes the complete graph and preserves projected identities"
    );
    let extra = tmp.path().join("aaa-unrelated.db");
    empty_merge_input(&extra);
    Connection::open(&extra)
        .unwrap()
        .execute_batch(
            "INSERT INTO files VALUES(1,'/unrelated.c','',0);
         INSERT INTO functions VALUES(1,'unrelated',1,1,2,'external','void()',1,0,0,NULL);",
        )
        .unwrap();
    let extended = tmp.path().join("extended.db");
    merge_databases(
        &[extra, output_again],
        &MergeOptions {
            output: extended.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert_eq!(
        projected_ids(&Connection::open(extended).unwrap()),
        ids,
        "adding unrelated functions must preserve contracted edge IDs"
    );
    assert_eq!(
        again
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        0
    );
}

#[test]
fn merge_keeps_unresolved_internal_calls_file_local() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            "static int hidden(void); int run(void) { return hidden(); }",
        ),
        ("provider", "int hidden(void) { return 1; }"),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.c"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let output = tmp.path().join("merged.db");
    let report = merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(output).unwrap();
    let callee: (String, i64) = conn.query_row(
        "SELECT f.linkage, f.is_defined FROM call_edges e JOIN functions f ON f.id=e.callee_fn_id
         JOIN functions caller ON caller.id=e.caller_fn_id WHERE caller.name='run'",
        [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(callee, ("internal".into(), 0));
    assert_eq!(report.cross_repo_calls_resolved, 0);
}

/// Analyze a single-source executable with build metadata and a shared include.
fn analyze_executable(
    repo: &std::path::Path,
    include: &std::path::Path,
    db: &std::path::Path,
    dep: bool,
) {
    fs::write(
        repo.join("compile_commands.json"),
        serde_json::json!([
            {"directory": repo, "file": "main.cpp", "output": "main.o",
             "arguments": ["c++", "-I", include, "-c", "main.cpp", "-o", "main.o"]}
        ])
        .to_string(),
    )
    .unwrap();
    fs::write(
        repo.join("link_commands.json"),
        serde_json::json!([
            {"directory": repo, "output": "app", "arguments": ["c++", "main.o", "-o", "app"]}
        ])
        .to_string(),
    )
    .unwrap();
    let mut command = Command::new(trace_cli_bin());
    command.arg("analyze").arg(repo).arg("-o").arg(db);
    if dep {
        command.arg("--dep").arg(include);
    }
    assert!(command.status().unwrap().success());
}

#[test]
fn shared_header_images_do_not_collide_or_make_external_calls_ambiguous() {
    let tmp = tempdir().unwrap();
    let include = tmp.path().join("include");
    fs::create_dir(&include).unwrap();
    fs::write(
        include.join("common.h"),
        "int local(); inline int common() { return local(); }\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for name in ["one", "two"] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            "#include \"common.h\"\nint local() { return 1; } int main() { return common(); }\n",
        )
        .unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_executable(&repo, &include, &db, false);
        inputs.push(db);
    }
    let caller = tmp.path().join("caller");
    fs::create_dir(&caller).unwrap();
    fs::write(
        caller.join("caller.cpp"),
        "int common(); int common(char *);
         int run() { return common(); }
         int fallback(char *p) { return common(p); }
         int callback(int (*fn)()) { return fn(); }
         int start() { return callback(common); }\n",
    )
    .unwrap();
    let caller_db = tmp.path().join("caller.db");
    analyze_repo(&caller, &caller_db);
    inputs.push(caller_db);
    let output = tmp.path().join("merged.db");
    for reverse in [false, true] {
        if reverse {
            inputs.reverse();
        }
        let report = merge_databases(
            &inputs,
            &MergeOptions {
                output: output.clone(),
                verbose: false,
            },
        )
        .unwrap();
        let collisions: Vec<_> = report
            .warnings
            .iter()
            .filter(|w| w.kind == WarningKind::MultipleDefinitions)
            .map(|w| w.symbol.as_deref().unwrap())
            .collect();
        assert_eq!(
            collisions,
            ["local", "main"],
            "shared source copies are not collisions"
        );
        assert_eq!(report.ambiguous_calls, 0);
        assert_eq!(report.cross_repo_calls_resolved, 3);
        let conn = Connection::open(&output).unwrap();
        let common: (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT target_id) FROM functions WHERE name='common' AND is_defined=1",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(common, (2, 2), "retain both image-owned definitions");
        // An external caller must reach both copies and their own local callees.
        let paths: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT local.file_id) FROM call_edges start
             JOIN functions caller ON caller.id=start.caller_fn_id
             JOIN functions common ON common.id=start.callee_fn_id
             JOIN call_edges body ON body.caller_fn_id=common.id
             JOIN functions local ON local.id=body.callee_fn_id
             WHERE caller.name IN ('run', 'fallback') AND common.name='common' AND local.name='local'
             AND start.resolution='direct' AND common.target_id=local.target_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(paths, (4, 2));
        let indirect: i64 = conn.query_row(
            "SELECT COUNT(*) FROM call_edges e JOIN functions caller ON caller.id=e.caller_fn_id
             JOIN functions callee ON callee.id=e.callee_fn_id
             WHERE caller.name='callback' AND callee.name='common' AND e.resolution='indirect'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(
            indirect, 2,
            "shared-origin callback copies preserve indirect resolution"
        );
        let false_diagnostics: i64 = conn.query_row(
            "SELECT COUNT(*) FROM diagnostics WHERE stage='merge' AND message LIKE '%common()%'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(false_diagnostics, 0);
    }
}

#[test]
fn ambiguous_legacy_declaration_stays_separate_in_either_input_order() {
    let tmp = tempdir().unwrap();
    let include = tmp.path().join("include");
    fs::create_dir(&include).unwrap();
    fs::write(
        include.join("common.h"),
        "struct Q {};\n#ifndef EXTRA\n#define EXTRA\n#endif\nvoid take(Q*&); EXTRA\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "legacy",
            "#include \"common.h\"\nint main() { Q* p = nullptr; take(p); }\n",
        ),
        (
            "current",
            "#define EXTRA void take(Q*&&);\n#include \"common.h\"\nint main() {}\n",
        ),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("main.cpp"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_executable(&repo, &include, &db, false);
        if name == "legacy" {
            let conn = Connection::open(&db).unwrap();
            assert_eq!(
                conn.execute(
                    "UPDATE functions SET signature = 'take(Q*)' WHERE name = 'take'",
                    []
                )
                .unwrap(),
                1,
            );
            trace_db::record_database_identity(&conn).unwrap();
        }
        inputs.push(db);
    }
    for reverse in [false, true] {
        if reverse {
            inputs.reverse();
        }
        let output = tmp.path().join(format!("merged-{reverse}.db"));
        merge_databases(
            &inputs,
            &MergeOptions {
                output: output.clone(),
                verbose: false,
            },
        )
        .unwrap();
        let conn = Connection::open(output).unwrap();
        let declarations: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT file_id || ':' || line_start)
                 FROM functions WHERE name = 'take' AND is_defined = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(declarations, (3, 1));
        let linked_declaration: String = conn
            .query_row(
                "SELECT f.signature FROM call_edges e JOIN functions f ON f.id = e.callee_fn_id
                 WHERE f.name = 'take'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(linked_declaration, "take(Q*)");
    }
}

#[test]
fn strong_definition_collisions_include_legacy_signatures() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    for name in ["legacy", "current"] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), "struct Q {}; void take(Q*) {}").unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        if name == "legacy" {
            let conn = Connection::open(&db).unwrap();
            assert_eq!(
                conn.execute(
                    "UPDATE functions SET signature = 'take(Q*)'
                     WHERE signature = 'take(Q*) [refs=value]'",
                    [],
                )
                .unwrap(),
                1,
            );
            trace_db::record_database_identity(&conn).unwrap();
        }
        inputs.push(db);
    }
    let report = merge_databases(
        &inputs,
        &MergeOptions {
            output: tmp.path().join("merged.db"),
            verbose: false,
        },
    )
    .unwrap();
    let collisions: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| warning.kind == WarningKind::MultipleDefinitions)
        .collect();
    assert_eq!(collisions.len(), 1);
    assert_eq!(collisions[0].symbol.as_deref(), Some("take"));
}

#[test]
fn shared_header_copies_keep_one_definition_origin_across_reference_signature_versions() {
    let tmp = tempdir().unwrap();
    let include = tmp.path().join("include");
    fs::create_dir(&include).unwrap();
    fs::write(
        include.join("common.h"),
        "struct Q {}; inline int take(Q*) { return 1; } int shared_decl(Q*);\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for name in ["legacy", "legacy_copy", "current"] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            r#"#include "common.h"
int main() { return take(nullptr) + shared_decl(nullptr); }
"#,
        )
        .unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_executable(&repo, &include, &db, false);
        if name != "current" {
            let conn = Connection::open(&db).unwrap();
            assert_eq!(
                conn.execute(
                    "UPDATE functions SET signature = name || '(Q*)'
                     WHERE name IN ('take', 'shared_decl') AND signature = name || '(Q*) [refs=value]'",
                    [],
                )
                .unwrap(),
                2
            );
            trace_db::record_database_identity(&conn).unwrap();
        }
        inputs.push(db);
    }
    let caller = tmp.path().join("caller");
    fs::create_dir(&caller).unwrap();
    fs::write(
        caller.join("caller.cpp"),
        "struct Q; int take(Q*); int run(Q* p) { return take(p); }",
    )
    .unwrap();
    let caller_db = tmp.path().join("caller.db");
    analyze_repo(&caller, &caller_db);
    inputs.push(caller_db);
    let output = tmp.path().join("merged.db");
    let mut first_edge_ids = None;
    for _ in 0..2 {
        let report = merge_databases(
            &inputs,
            &MergeOptions {
                output: output.clone(),
                verbose: false,
            },
        )
        .unwrap();
        assert_eq!(report.ambiguous_calls, 0);
        let conn = Connection::open(&output).unwrap();
        let direct_images: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT callee.target_id) FROM call_edges e
                 JOIN functions caller ON caller.id = e.caller_fn_id
                 JOIN functions callee ON callee.id = e.callee_fn_id
                 WHERE caller.name = 'run' AND callee.name = 'take' AND e.resolution = 'direct'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(direct_images, 3);
        let declaration: (String, Option<i64>) = conn
            .query_row(
                "SELECT signature, target_id FROM functions
                 WHERE name = 'shared_decl' AND is_defined = 0 AND line_start > 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            declaration,
            ("shared_decl(Q*) [refs=value]".to_owned(), None)
        );
        let edge_ids: Vec<i64> = conn
            .prepare(
                "SELECT e.id FROM call_edges e JOIN functions f ON f.id = e.callee_fn_id
                 WHERE f.name = 'shared_decl' ORDER BY e.id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(edge_ids.len(), 3);
        assert_eq!(
            *first_edge_ids.get_or_insert_with(|| edge_ids.clone()),
            edge_ids
        );
        let copies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM functions
             WHERE name = 'shared_decl' AND is_defined = 0 AND line_start > 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(copies, 1);
        inputs.reverse();
    }
}

#[test]
fn shared_header_unresolved_callgraph_matches_joint_analysis() {
    let tmp = tempdir().unwrap();
    let sources = tmp.path().join("sources");
    fs::create_dir(&sources).unwrap();
    let header = sources.join("h.h");
    fs::write(
        &header,
        "typedef void(*fp)(void);\nextern fp g_cb;\nvoid ext(void);\n\
         inline void shared_fn(){ g_cb(); ext(); }\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for name in ["one", "two"] {
        let repo = sources.join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            format!(
                "#include \"{}\"\nvoid {name}() {{ shared_fn(); }}\n",
                header.display()
            ),
        )
        .unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let joint = tmp.path().join("joint.db");
    analyze_repo(&sources, &joint);
    let merged = tmp.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: merged.clone(),
            verbose: false,
        },
    )
    .unwrap();

    let mut graphs = Vec::new();
    for (db, copies) in [(&joint, 1), (&merged, 2)] {
        let conn = Connection::open(db).unwrap();
        let caller: i64 = conn
            .query_row(
                "SELECT id FROM functions WHERE name = 'shared_fn' AND is_defined = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let sites: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM call_sites WHERE caller_fn_id = ?1 AND callee_text = 'g_cb'",
                [caller],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sites, copies, "the merged export retains each input's site");
        let graph = trace_db::call_graph(&conn, caller, trace_db::Direction::Down, 2).unwrap();
        let mut edges: Vec<_> = graph
            .edges
            .iter()
            .map(|edge| {
                (
                    graph.nodes[&edge.to].label.clone(),
                    edge.label.clone(),
                    edge.site.path.clone(),
                    edge.site.line,
                    edge.site.col,
                )
            })
            .collect();
        edges.sort();
        assert_eq!(
            edges.len(),
            2,
            "one external edge and one unresolved leaf: {edges:?}"
        );
        assert_eq!(edges[0].0, "ext");
        assert_eq!(edges[0].1, "external");
        assert_eq!(edges[1].0, "g_cb");
        assert_eq!(edges[1].1, "unresolved");
        graphs.push(edges);
    }
    assert_eq!(graphs[0], graphs[1]);
}

#[test]
fn shared_header_prototypes_deduplicate_across_images_and_keep_owner_visibility() {
    let tmp = tempdir().unwrap();
    let include = tmp.path().join("include");
    fs::create_dir(&include).unwrap();
    fs::write(
        include.join("service.h"),
        "int service(); inline int helper() { return 1; }\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for (name, dep) in [("consumer", true), ("owner", false)] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            "#include \"service.h\"\nint main() { return service() + helper(); }\n",
        )
        .unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_executable(&repo, &include, &db, dep);
        let conn = Connection::open(&db).unwrap();
        let prototype: (i64, i64) = conn
            .query_row(
                "SELECT is_dep, target_id IS NOT NULL FROM functions WHERE name='service'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(prototype, (i64::from(dep), 1));
        inputs.push(db);
    }
    let output = tmp.path().join("merged.db");
    for reverse in [false, true] {
        if reverse {
            inputs.reverse();
        }
        let report = merge_databases(
            &inputs,
            &MergeOptions {
                output: output.clone(),
                verbose: false,
            },
        )
        .unwrap();
        assert_eq!(report.header_functions_deduped, 1);
        let conn = Connection::open(&output).unwrap();
        let prototypes: (i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), SUM(is_dep), SUM(target_id IS NOT NULL) FROM functions WHERE name='service'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(
            prototypes,
            (1, 0, 0),
            "a shared prototype belongs to no single image"
        );
        let helpers: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), SUM(is_dep) FROM functions WHERE name='helper'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            helpers,
            (2, 0),
            "owner visibility reaches the dependency's declaration and the owner's body"
        );
        let visible_calls: i64 = conn.query_row(
            "SELECT COUNT(*) FROM call_edges e JOIN functions caller ON caller.id=e.caller_fn_id
             JOIN functions callee ON callee.id=e.callee_fn_id
             WHERE callee.name='service' AND caller.is_dep=0 AND callee.is_dep=0",
            [], |r| r.get(0)).unwrap();
        assert_eq!(visible_calls, 2);
    }
}

#[test]
fn merge_preserves_functions_in_distinct_link_targets() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("common.c"),
        "__attribute__((weak)) int leaf(void) { return 1; } int run(void) { return leaf(); }",
    )
    .unwrap();
    fs::write(
        repo.join("compile_commands.json"),
        serde_json::json!([
            {"directory": repo, "file": "common.c", "output": "common.o",
             "arguments": ["cc", "-c", "common.c", "-o", "common.o"]}
        ])
        .to_string(),
    )
    .unwrap();
    fs::write(
        repo.join("link_commands.json"),
        serde_json::json!([
            {"directory": repo, "output": "one", "arguments": ["cc", "common.o", "-o", "one"]},
            {"directory": repo, "output": "two", "arguments": ["cc", "common.o", "-o", "two"]}
        ])
        .to_string(),
    )
    .unwrap();
    let input = tmp.path().join("input.db");
    analyze_repo(&repo, &input);
    let graph = |path: &std::path::Path| {
        let conn = Connection::open(path).unwrap();
        let rows = conn.prepare("SELECT caller.name, ct.name, callee.name, dt.name FROM call_edges e
            JOIN functions caller ON caller.id=e.caller_fn_id JOIN link_targets ct ON ct.id=caller.target_id
            JOIN functions callee ON callee.id=e.callee_fn_id JOIN link_targets dt ON dt.id=callee.target_id
            ORDER BY ct.name, caller.name, dt.name, callee.name").unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        rows
    };
    let before = graph(&input);
    assert_eq!(before.len(), 2);
    let provider = tmp.path().join("provider");
    fs::create_dir(&provider).unwrap();
    fs::write(provider.join("leaf.c"), "int leaf(void) { return 2; }").unwrap();
    let provider_db = tmp.path().join("provider.db");
    analyze_repo(&provider, &provider_db);
    let output = tmp.path().join("merged.db");
    for inputs in [
        vec![&input],
        vec![&input, &provider_db],
        vec![&provider_db, &input],
    ] {
        let report = merge_databases(
            &inputs,
            &MergeOptions {
                output: output.clone(),
                verbose: false,
            },
        )
        .unwrap();
        assert_eq!(
            graph(&output),
            before,
            "merging must retain each link image's resolved weak functions"
        );
        assert!(!report
            .warnings
            .iter()
            .any(|w| w.kind == WarningKind::WeakOverride));
    }
}

#[test]
fn merge_keeps_all_exact_candidates_in_the_callers_target() {
    let tmp = tempdir().unwrap();
    let input = tmp.path().join("input.db");
    empty_merge_input(&input);
    // Exercise an unresolved edge directly: the ordinary analyzer already
    // resolves these definitions and does not leave that edge for the merger.
    Connection::open(&input).unwrap().execute_batch(
        "INSERT INTO files VALUES (1, '/source/code.cpp', '', 0);
         INSERT INTO link_targets VALUES (1, 'app', 'app'), (2, 'other', 'other');
         INSERT INTO functions (id,name,file_id,line_start,line_end,linkage,signature,is_defined,target_id) VALUES
           (1, 'run', 1, 1, 1, 'external', 'run()', 1, 1),
           (2, 'query', 1, 2, 2, 'external', 'query()', 0, 1),
           (3, 'query', 1, 3, 3, 'external', 'query()', 1, 1),
           (4, 'query', 1, 4, 4, 'external', 'query()', 1, 1),
           (5, 'query', 1, 5, 5, 'external', 'query()', 1, 2);
         INSERT INTO call_sites (id,caller_fn_id,file_id,line,col,callee_text,is_direct)
           VALUES (1,1,1,1,1,'query',1);
         INSERT INTO call_edges VALUES (1,1,1,2,'external');"
    ).unwrap();
    let output = tmp.path().join("merged.db");
    let report = merge_databases(
        &[input],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert_eq!(report.ambiguous_calls, 1);
    let conn = Connection::open(output).unwrap();
    let rows = conn
        .prepare(
            "SELECT f.line_start, e.resolution FROM call_edges e
        JOIN functions f ON f.id=e.callee_fn_id ORDER BY f.line_start",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, [(3, "ambiguous".into()), (4, "ambiguous".into())]);
}

#[test]
fn fallback_strength_selection_requires_matching_bindings() {
    for missing_bindings in [false, true] {
        let tmp = tempdir().unwrap();
        let mut inputs = Vec::new();
        for (name, source) in [
            ("caller", "int take(...); int run() { return take(); }"),
            (
                "legacy",
                "struct Q {}; __attribute__((weak)) int take(Q*) { return 1; }",
            ),
            ("current", "struct Q {}; int take(Q*) { return 2; }"),
        ] {
            let repo = tmp.path().join(name);
            fs::create_dir(&repo).unwrap();
            fs::write(repo.join("code.cpp"), source).unwrap();
            let db = tmp.path().join(format!("{name}.db"));
            analyze_repo(&repo, &db);
            if name == "legacy" && missing_bindings {
                let conn = Connection::open(&db).unwrap();
                assert_eq!(
                    conn.execute(
                        "UPDATE functions SET signature = 'take(Q*)'
                     WHERE signature = 'take(Q*) [refs=value]' AND is_weak = 1",
                        [],
                    )
                    .unwrap(),
                    1
                );
                trace_db::record_database_identity(&conn).unwrap();
            }
            inputs.push(db);
        }
        let output = tmp.path().join("merged.db");
        let report = merge_databases(
            &inputs,
            &MergeOptions {
                output: output.clone(),
                verbose: false,
            },
        )
        .unwrap();
        assert_eq!(report.ambiguous_calls, usize::from(missing_bindings));
        let conn = Connection::open(output).unwrap();
        let targets: Vec<(i64, String)> = conn
        .prepare(
            "SELECT target.is_weak, e.resolution FROM call_edges e
             JOIN functions caller ON caller.id = e.caller_fn_id
             JOIN functions target ON target.id = e.callee_fn_id WHERE caller.name = 'run' ORDER BY target.is_weak",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
        if missing_bindings {
            assert_eq!(targets, [(0, "ambiguous".into()), (1, "ambiguous".into())]);
        } else {
            assert_eq!(targets, [(0, "direct".into())]);
        }
    }
}

#[test]
fn merge_fallback_does_not_discard_a_different_weak_overload() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        ("caller", "int query(char *); int run(char *p) { return query(p); }"),
        ("provider", "int query(int x) { return x; } __attribute__((weak)) int query(double x) { return 2; }"),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let output = tmp.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(output).unwrap();
    let callees = conn
        .prepare(
            "SELECT f.signature, e.resolution FROM call_edges e
        JOIN functions f ON f.id=e.callee_fn_id JOIN functions caller ON caller.id=e.caller_fn_id
        WHERE caller.name='run' ORDER BY f.signature",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        callees,
        [
            ("query(double)".into(), "ambiguous".into()),
            ("query(int)".into(), "ambiguous".into())
        ]
    );
}

#[test]
fn test_cross_repo_callgraph_restoration() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Repo 1: caller calling an external function `compute_hash`
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("main.c"),
        r#"
        extern int compute_hash(int input);
        int run_app(int x) {
            return compute_hash(x);
        }
        "#,
    )
    .unwrap();

    // Repo 2: callee defining `compute_hash`
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("hash.c"),
        r#"
        int helper(int v) {
            return v * 31;
        }
        int compute_hash(int input) {
            return helper(input);
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("repo_a.db");
    let db_b = root.join("repo_b.db");
    let db_merged = root.join("unified.db");

    // Run trace analyze on repo A
    analyze_repo(&repo_a, &db_a);

    // Run trace analyze on repo B
    analyze_repo(&repo_b, &db_b);

    // Verify before merge: db_a has external call edge to compute_hash
    {
        let conn_a = Connection::open(&db_a).unwrap();
        let resolution: String = conn_a
            .query_row(
                "SELECT ce.resolution FROM call_edges ce \
                 JOIN functions caller ON caller.id = ce.caller_fn_id \
                 JOIN functions callee ON callee.id = ce.callee_fn_id \
                 WHERE caller.name = 'run_app' AND callee.name = 'compute_hash'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(resolution, "external");

        let is_defined: i64 = conn_a
            .query_row(
                "SELECT is_defined FROM functions WHERE name = 'compute_hash'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(is_defined, 0);
    }

    // Now run merge
    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge failed");

    assert_eq!(report.input_dbs.len(), 2);
    assert_eq!(report.cross_repo_calls_resolved, 1);
    assert_eq!(report.external_calls_unresolved, 0);

    // Verify in merged DB:
    // 1. compute_hash is now is_defined = 1
    // 2. call edge from run_app to compute_hash is now resolution = 'direct'
    {
        let conn_m = Connection::open(&db_merged).unwrap();
        let (resolution, is_defined, callee_file): (String, i64, String) = conn_m
            .query_row(
                "SELECT ce.resolution, callee.is_defined, f.path FROM call_edges ce \
                 JOIN functions caller ON caller.id = ce.caller_fn_id \
                 JOIN functions callee ON callee.id = ce.callee_fn_id \
                 JOIN files f ON f.id = callee.file_id \
                 WHERE caller.name = 'run_app' AND callee.name = 'compute_hash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();

        assert_eq!(resolution, "direct");
        assert_eq!(is_defined, 1);
        assert!(callee_file.contains("hash.c"));
    }

    // Verify `trace inspect callchain` works across repositories on the merged DB!
    let output = Command::new("cargo")
        .args([
            "run",
            "-q",
            "-p",
            "trace-cli",
            "--",
            "inspect",
            db_merged.to_str().unwrap(),
            "callchain",
            "--from",
            "run_app",
            "--to",
            "helper",
        ])
        .output()
        .expect("failed to run inspect callchain");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("run_app"));
    assert!(stdout.contains("compute_hash"));
    assert!(stdout.contains("helper"));
}

#[test]
fn test_merge_problem_reporting() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Repo 1: calls an unresolved external `missing_system_api`, and calls `shared_calc`
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("main.c"),
        r#"
        extern void missing_system_api(void);
        extern int shared_calc(int x);
        int client(int a) {
            missing_system_api();
            return shared_calc(a);
        }
        "#,
    )
    .unwrap();

    // Repo 2: defines `shared_calc` (strong)
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("calc_b.c"),
        r#"
        int shared_calc(int x) {
            return x + 10;
        }
        "#,
    )
    .unwrap();

    // Repo 3: also defines `shared_calc` (conflicting strong definition)
    let repo_c = root.join("repo_c");
    fs::create_dir_all(&repo_c).unwrap();
    fs::write(
        repo_c.join("calc_c.c"),
        r#"
        int shared_calc(int x) {
            return x * 2;
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("repo_a.db");
    let db_b = root.join("repo_b.db");
    let db_c = root.join("repo_c.db");
    let db_merged = root.join("merged_with_problems.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b), (&repo_c, &db_c)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b, &db_c],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should complete with warnings");

    assert_eq!(report.input_dbs.len(), 3);
    assert_eq!(report.external_calls_unresolved, 1);

    // Verify multiple definition collision warning was generated
    let collision_warning = report
        .warnings
        .iter()
        .find(|w| w.kind == WarningKind::MultipleDefinitions);
    assert!(collision_warning.is_some());
    let w = collision_warning.unwrap();
    assert_eq!(w.symbol.as_deref(), Some("shared_calc"));
    assert!(w.message.contains("multiple strong definitions"));

    // Verify unresolved external warning was generated
    let unresolved_warning = report
        .warnings
        .iter()
        .find(|w| w.kind == WarningKind::UnresolvedExternal);
    assert!(unresolved_warning.is_some());
    let u = unresolved_warning.unwrap();
    assert_eq!(u.symbol.as_deref(), Some("missing_system_api"));

    // Verify diagnostics recorded in the merged database
    let conn = Connection::open(&db_merged).unwrap();
    let merge_diags: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM diagnostics WHERE stage = 'merge'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(merge_diags >= 2);
}

#[test]
fn test_cli_trace_merge() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();

    fs::write(
        repo_a.join("a.c"),
        "extern void bar(void); void foo(void) { bar(); }",
    )
    .unwrap();
    fs::write(repo_b.join("b.c"), "void bar(void) {}").unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_out = root.join("unified_cli.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(repo, db);
    }

    // Run trace-merge CLI binary
    let output = Command::new(trace_bin())
        .args([
            db_a.to_str().unwrap(),
            db_b.to_str().unwrap(),
            "-o",
            db_out.to_str().unwrap(),
            "--verbose",
        ])
        .output()
        .expect("failed to run trace-merge binary");

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("merge complete"));
    assert!(stderr.contains("cross-repo resolved"));
    assert!(stderr.contains("0 IPC bridges and 0 member calls reconstructed"));
    assert!(db_out.exists());
}

#[test]
fn test_weak_symbol_override_across_repos() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();

    // Repo A defines a weak function `get_version` and calls it
    fs::write(
        repo_a.join("a.c"),
        r#"
        __attribute__((weak)) int get_version(void) {
            return 1;
        }
        int check_version(void) {
            return get_version();
        }
        "#,
    )
    .unwrap();

    // Repo B defines a strong `get_version`
    fs::write(
        repo_b.join("b.c"),
        r#"
        int get_version(void) {
            return 2;
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged_weak.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert!(report
        .warnings
        .iter()
        .any(|w| w.kind == WarningKind::WeakOverride));

    // Verify in merged DB that the call from check_version is retargeted to Repo B's strong definition
    let conn = Connection::open(&db_merged).unwrap();
    let (callee_is_weak, callee_file): (i64, String) = conn
        .query_row(
            "SELECT callee.is_weak, f.path FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             JOIN files f ON f.id = callee.file_id \
             WHERE caller.name = 'check_version' AND callee.name = 'get_version'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    assert_eq!(callee_is_weak, 0); // Strong definition won!
    assert!(callee_file.contains("b.c"));
}

#[test]
fn test_invalid_and_duplicate_inputs() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Empty inputs
    let err = merge_databases::<&str>(
        &[],
        &MergeOptions {
            output: root.join("out.db"),
            verbose: false,
        },
    );
    assert!(err.is_err());
    assert!(err.unwrap_err().to_string().contains("no input databases"));

    // Non-existent input
    let err = merge_databases(
        &[root.join("nonexistent.db")],
        &MergeOptions {
            output: root.join("out.db"),
            verbose: false,
        },
    );
    assert!(err.is_err());
}

#[test]
fn test_cross_repo_cpp_overload_resolution() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Repo 1: caller calling overloaded external functions
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("main.cpp"),
        r#"
        int process(int x);
        int process(double y);

        int caller_int(int a) {
            return process(a);
        }

        int caller_double(double b) {
            return process(b);
        }
        "#,
    )
    .unwrap();

    // Repo 2: callee defining both overloads
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("impl.cpp"),
        r#"
        int process(int x) {
            return x * 2;
        }

        int process(double y) {
            return (int)(y * 3.0);
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    analyze_repo(&repo_a, &db_a);

    analyze_repo(&repo_b, &db_b);

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    // Both calls should be resolved without treating overloads as multiple definition collisions
    assert_eq!(report.cross_repo_calls_resolved, 2);
    assert_eq!(
        report
            .warnings
            .iter()
            .filter(|w| w.kind == WarningKind::MultipleDefinitions)
            .count(),
        0
    );

    let conn = Connection::open(&db_merged).unwrap();
    let int_edge: (String, String, String) = conn
        .query_row(
            "SELECT caller.name, callee.signature, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             WHERE caller.name = 'caller_int'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(int_edge.0, "caller_int");
    assert_eq!(int_edge.1, "process(int)");
    assert_eq!(int_edge.2, "direct");

    let double_edge: (String, String, String) = conn
        .query_row(
            "SELECT caller.name, callee.signature, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             WHERE caller.name = 'caller_double'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(double_edge.0, "caller_double");
    assert_eq!(double_edge.1, "process(double)");
    assert_eq!(double_edge.2, "direct");
}

#[test]
fn test_ambiguous_calls_produce_edges_to_all_candidates() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Lib A defines strong `init` and weak `hook`
    let lib_a = root.join("lib_a");
    fs::create_dir_all(&lib_a).unwrap();
    fs::write(
        lib_a.join("a.c"),
        r#"
        void init(void) {}
        __attribute__((weak)) void hook(void) {}
        "#,
    )
    .unwrap();

    // Lib B defines strong `init` and weak `hook`
    let lib_b = root.join("lib_b");
    fs::create_dir_all(&lib_b).unwrap();
    fs::write(
        lib_b.join("b.c"),
        r#"
        void init(void) {}
        __attribute__((weak)) void hook(void) {}
        "#,
    )
    .unwrap();

    // App calls `init` and `hook`
    let app = root.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("main.c"),
        r#"
        extern void init(void);
        extern void hook(void);
        void run(void) {
            init();
            hook();
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("lib_a.db");
    let db_b = root.join("lib_b.db");
    let db_app = root.join("app.db");
    let db_merged = root.join("merged.db");

    for (dir, db) in [(&lib_a, &db_a), (&lib_b, &db_b), (&app, &db_app)] {
        analyze_repo(dir, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b, &db_app],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert!(report.ambiguous_calls >= 2);

    let conn = Connection::open(&db_merged).unwrap();

    // Check that `init` has edges to BOTH definitions in libA and libB
    let mut stmt = conn
        .prepare(
            "SELECT f.path, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             JOIN files f ON f.id = callee.file_id \
             WHERE caller.name = 'run' AND callee.name = 'init' \
             ORDER BY f.path",
        )
        .unwrap();
    let init_edges: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(
        init_edges.len(),
        2,
        "must emit edge to both strong candidates for may-analysis: {init_edges:?}"
    );
    assert!(init_edges.iter().all(|(_, res)| res == "ambiguous"));
    assert!(init_edges.iter().any(|(p, _)| p.contains("lib_a")));
    assert!(init_edges.iter().any(|(p, _)| p.contains("lib_b")));

    // Check that `hook` has edges to BOTH weak definitions in libA and libB
    let mut stmt = conn
        .prepare(
            "SELECT f.path, callee.is_defined, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             JOIN files f ON f.id = callee.file_id \
             WHERE caller.name = 'run' AND callee.name = 'hook' \
             ORDER BY f.path",
        )
        .unwrap();
    let hook_edges: Vec<(String, i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(
        hook_edges.len(),
        2,
        "must emit edge to both weak candidates for may-analysis: {hook_edges:?}"
    );
    assert!(hook_edges
        .iter()
        .all(|(_, is_def, res)| *is_def == 1 && res == "ambiguous"));
    assert!(hook_edges.iter().any(|(p, _, _)| p.contains("lib_a")));
    assert!(hook_edges.iter().any(|(p, _, _)| p.contains("lib_b")));
}

#[test]
fn test_array_parameter_decay_signature_matching() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Caller declares `void take_arr(int a[])`
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("caller.c"),
        r#"
        extern void take_arr(int a[]);
        void call_it(void) {
            int nums[5] = {0};
            take_arr(nums);
        }
        "#,
    )
    .unwrap();

    // Callee defines `void take_arr(int *a)`
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("callee.c"),
        r#"
        void take_arr(int *a) {
            (void)a;
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    for (dir, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(dir, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert_eq!(report.cross_repo_calls_resolved, 1);
    assert_eq!(report.external_calls_unresolved, 0);

    let conn = Connection::open(&db_merged).unwrap();
    let (resolution, is_defined): (String, i64) = conn
        .query_row(
            "SELECT ce.resolution, callee.is_defined FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             WHERE caller.name = 'call_it' AND callee.name = 'take_arr'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(resolution, "direct");
    assert_eq!(is_defined, 1);
}

#[test]
fn test_multi_weak_summary_count_and_edge_deduplication() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    let repo_c = root.join("repo_c");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::create_dir_all(&repo_c).unwrap();

    // Repo A defines a weak function `get_plugin` and calls it locally
    fs::write(
        repo_a.join("a.c"),
        r#"
        __attribute__((weak)) int get_plugin(void) {
            return 1;
        }
        int run_plugin(void) {
            return get_plugin();
        }
        "#,
    )
    .unwrap();

    // Repo B defines another weak definition of `get_plugin`
    fs::write(
        repo_b.join("b.c"),
        r#"
        __attribute__((weak)) int get_plugin(void) {
            return 2;
        }
        "#,
    )
    .unwrap();

    // Repo C defines a third weak definition of `get_plugin`
    fs::write(
        repo_c.join("c.c"),
        r#"
        __attribute__((weak)) int get_plugin(void) {
            return 3;
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_c = root.join("c.db");
    let db_merged = root.join("merged.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b), (&repo_c, &db_c)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b, &db_c],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    // Summary line reports ambiguous call count matching the multi-weak arm!
    assert_eq!(report.ambiguous_calls, 1);

    let conn = Connection::open(&db_merged).unwrap();

    // Verify all 3 weak definitions have ambiguous edges
    let edges: Vec<(String, String)> = conn
        .prepare(
            "SELECT f.path, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             JOIN files f ON f.id = callee.file_id \
             WHERE caller.name = 'run_plugin' AND callee.name = 'get_plugin' \
             ORDER BY f.path",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(edges.len(), 3, "must emit edge to all 3 weak candidates");
    assert!(edges.iter().all(|(_, res)| res == "ambiguous"));

    // Verify no duplicate (call_site_id, callee_fn_id) edges exist in the entire database
    let dup_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ( \
                 SELECT call_site_id, callee_fn_id, COUNT(*) as cnt \
                 FROM call_edges \
                 WHERE call_site_id IS NOT NULL \
                 GROUP BY call_site_id, callee_fn_id \
                 HAVING cnt > 1 \
             )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        dup_count, 0,
        "no duplicate (call_site_id, callee_fn_id) edges allowed"
    );
}

#[test]
fn test_fallback_overloads_emit_ambiguous_and_no_duplicates() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();

    // Repo B defines multiple overloads of `query`
    fs::write(
        repo_b.join("query.cpp"),
        r#"
        int query(int a, int b) { return a + b; }
        int query(int a, int b, int c) { return a + b + c; }
        "#,
    )
    .unwrap();

    // Repo A calls an unmatching external declaration of `query` (fallback to same-name)
    fs::write(
        repo_a.join("caller.cpp"),
        r#"
        extern int query(int a);
        int invoke(int x) {
            return query(x);
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert_eq!(report.ambiguous_calls, 1);

    let conn = Connection::open(&db_merged).unwrap();

    // Fallback must emit ambiguous edges to BOTH overloads in repo B,
    // rather than picking one arbitrarily with same-database/same-target preference.
    let edges: Vec<(String, String)> = conn
        .prepare(
            "SELECT callee.signature, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             WHERE caller.name = 'invoke' AND callee.name = 'query' \
             ORDER BY callee.signature",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(
        edges.len(),
        2,
        "must emit ambiguous edge to both fallback overloads"
    );
    assert!(edges.iter().all(|(_, res)| res == "ambiguous"));

    // Verify no duplicate (call_site_id, callee_fn_id) edges
    let dup_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ( \
                 SELECT call_site_id, callee_fn_id, COUNT(*) as cnt \
                 FROM call_edges \
                 WHERE call_site_id IS NOT NULL \
                 GROUP BY call_site_id, callee_fn_id \
                 HAVING cnt > 1 \
             )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dup_count, 0);
}

#[test]
fn test_fn_prefix_overload_resolution_not_treated_as_generic() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Repo B defines overloads of a function whose name starts with "fn_"
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("compute.cpp"),
        r#"
        int fn_compute(int a) { return a * 2; }
        int fn_compute(double a) { return (int)(a * 3.0); }
        "#,
    )
    .unwrap();

    // Repo A calls fn_compute(int)
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("main.cpp"),
        r#"
        extern int fn_compute(int a);
        int run(int x) { return fn_compute(x); }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert_eq!(report.cross_repo_calls_resolved, 1);
    assert_eq!(report.ambiguous_calls, 0);

    let conn = Connection::open(&db_merged).unwrap();
    let edges: Vec<(String, String)> = conn
        .prepare(
            "SELECT callee.signature, ce.resolution FROM call_edges ce \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             WHERE caller.name = 'run' AND callee.name = 'fn_compute'",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(edges.len(), 1, "must resolve direct to fn_compute(int)");
    assert_eq!(edges[0].0, "fn_compute(int)");
    assert_eq!(edges[0].1, "direct");
}

#[test]
fn test_indirect_call_resolution_preserves_indirect_resolution() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Repo A has an indirect call through a function pointer pointing to an external declaration
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("main.c"),
        r#"
        extern int calculate(int x);
        int run(int (*fp)(int), int x) { return fp(x); }
        int entry(int x) { return run(calculate, x); }
        "#,
    )
    .unwrap();

    // Repo B defines calculate
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("calc.c"),
        r#"
        int calculate(int x) { return x * 10; }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert_eq!(report.cross_repo_calls_resolved, 1);

    let conn = Connection::open(&db_merged).unwrap();
    let (resolution, is_direct): (String, i64) = conn
        .query_row(
            "SELECT ce.resolution, cs.is_direct FROM call_edges ce \
             JOIN call_sites cs ON cs.id = ce.call_site_id \
             JOIN functions caller ON caller.id = ce.caller_fn_id \
             JOIN functions callee ON callee.id = ce.callee_fn_id \
             WHERE caller.name = 'run' AND callee.name = 'calculate'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    assert_eq!(
        resolution, "indirect",
        "must preserve original indirect resolution"
    );
    assert_eq!(is_direct, 0, "call site must remain indirect");
}

#[test]
fn test_weak_override_only_emitted_for_cross_repo_override() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Repo A has both weak and strong definitions (intra-repo weak override)
    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("a.c"),
        r#"
        __attribute__((weak)) int local_hook(void) { return 1; }
        int local_hook(void) { return 2; }
        int caller_a(void) { return local_hook(); }
        "#,
    )
    .unwrap();

    // Repo B is an unrelated repo
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("b.c"),
        r#"
        int unrelated(void) { return 42; }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    for (repo, db) in [(&repo_a, &db_a), (&repo_b, &db_b)] {
        analyze_repo(repo, db);
    }

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged,
            verbose: true,
        },
    )
    .expect("merge should succeed");

    // Intra-repo weak overrides must NOT trigger WeakOverride warning
    assert!(
        !report
            .warnings
            .iter()
            .any(|w| w.kind == WarningKind::WeakOverride),
        "intra-repo weak override must not generate cross-repo WeakOverride warning"
    );
}

#[test]
fn test_header_function_dedup_clears_is_dep_for_owner_repo() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    let include_dir = repo_b.join("include");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&include_dir).unwrap();

    fs::write(
        include_dir.join("service.h"),
        r#"
        #ifndef SERVICE_H
        #define SERVICE_H
        extern int svc_action(void);
        #endif
        "#,
    )
    .unwrap();

    // Repo A uses repo_b's include as a dependency root (--dep)
    fs::write(
        repo_a.join("consumer.c"),
        r#"
        #include "service.h"
        int use_svc(void) { return svc_action(); }
        "#,
    )
    .unwrap();

    // Repo B is the owner of service.h, analyzed directly without --dep
    fs::write(
        repo_b.join("owner.c"),
        r#"
        #include "service.h"
        int owner_init(void) { return svc_action(); }
        "#,
    )
    .unwrap();

    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    let db_merged = root.join("merged.db");

    // Analyze repo A with --dep pointing to include_dir
    let status_a = Command::new("cargo")
        .args([
            "run",
            "-q",
            "-p",
            "trace-cli",
            "--",
            "analyze",
            repo_a.to_str().unwrap(),
            "--include",
            include_dir.to_str().unwrap(),
            "--dep",
            include_dir.to_str().unwrap(),
            "-o",
            db_a.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status_a.success());

    // Analyze repo B without --dep
    let status_b = Command::new("cargo")
        .args([
            "run",
            "-q",
            "-p",
            "trace-cli",
            "--",
            "analyze",
            repo_b.to_str().unwrap(),
            "--include",
            include_dir.to_str().unwrap(),
            "-o",
            db_b.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status_b.success());

    // Merge databases: db_a first (where svc_action had is_dep = 1), then db_b (owner where is_dep = 0)
    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: true,
        },
    )
    .expect("merge should succeed");

    assert!(report.header_functions_deduped >= 1);

    let conn = Connection::open(&db_merged).unwrap();
    let is_dep: i64 = conn
        .query_row(
            "SELECT is_dep FROM functions WHERE name = 'svc_action'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        is_dep, 0,
        "deduplicated header function must have is_dep = 0 when owned by a non-dep repo"
    );
}

#[test]
fn test_cannot_overwrite_input_database() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(repo_a.join("a.c"), "void a(void) {}").unwrap();

    let db_a = root.join("a.db");

    analyze_repo(&repo_a, &db_a);

    let err = merge_databases(
        &[&db_a],
        &MergeOptions {
            output: db_a.clone(),
            verbose: false,
        },
    );

    assert!(err.is_err());
    let msg = err.unwrap_err().to_string();
    assert!(
        msg.contains("matches an input database"),
        "must error when output matches an input database: {msg}"
    );
}

fn empty_merge_input(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(trace_db::TABLES_V7).unwrap();
    conn.execute(
        "INSERT INTO analysis_run (trace_version, schema_version, target_root, created_at, options_json) \
         VALUES ('test', ?1, '/source', '0', '{}')",
        [trace_db::SCHEMA_VERSION],
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn merged_database_permissions_follow_umask() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let input = dir.path().join("input.db");
    empty_merge_input(&input);

    for (mask, expected) in [
        ("022", 0o644),
        ("077", 0o600),
        ("002", 0o644),
        ("000", 0o644),
    ] {
        let output = dir.path().join(format!("merged-{mask}.db"));
        // Change the umask only in a child process; other tests run concurrently.
        let result = Command::new("sh")
            .args([
                "-c",
                "umask \"$1\" && exec \"$2\" \"$3\" -o \"$4\"",
                "trace-merge-umask",
                mask,
            ])
            .arg(trace_bin())
            .arg(&input)
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "merge with umask {mask} failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            fs::metadata(&output).unwrap().permissions().mode() & 0o777,
            expected,
            "published database permissions with umask {mask}"
        );
    }
}

#[test]
fn merge_staging_does_not_overwrite_an_input_and_replaces_existing_output() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("unified.db");
    // This input occupied the old fixed staging filename.
    let input = output.with_extension("db.tmp");
    empty_merge_input(&input);
    let before = fs::read(&input).unwrap();
    fs::write(&output, "previous output").unwrap();

    merge_databases(
        &[&input],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();

    assert_eq!(
        fs::read(&input).unwrap(),
        before,
        "input must remain intact"
    );
    let conn = Connection::open(&output).unwrap();
    let stage: String = conn
        .query_row(
            "SELECT json_extract(options_json, '$.stage') FROM analysis_run",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stage, "merge");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn failed_merge_publication_keeps_destination_and_cleans_staging() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("input.db");
    empty_merge_input(&input);
    let before = fs::read(&input).unwrap();
    let output = dir.path().join("destination");
    fs::create_dir(&output).unwrap();
    fs::write(output.join("keep"), "existing data").unwrap();

    let error = merge_databases(
        &[&input],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap_err();

    assert!(error.to_string().contains("failed to publish"));
    assert_eq!(fs::read(&input).unwrap(), before);
    assert_eq!(
        fs::read_to_string(output.join("keep")).unwrap(),
        "existing data"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

/// #193: a member call on a class the calling repository never declares is
/// an external edge named after the class, which the merge relinks to the
/// repository defining the member.
#[test]
fn test_undeclared_receiver_member_call_relinks_to_defining_repo() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    let repo_a = root.join("repo_a");
    fs::create_dir_all(&repo_a).unwrap();
    fs::write(
        repo_a.join("main.cpp"),
        r#"
        #include "message_parcel.h"
        namespace OHOS {
        int Send(MessageParcel &data, MessageParcel *reply) {
            data.WriteInt32(1);
            reply->ReadInt32();
            return 0;
        }
        }
        "#,
    )
    .unwrap();

    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_b.join("message_parcel.h"),
        r#"
        namespace OHOS {
        class MessageParcel {
        public:
            bool WriteInt32(int value);
            int ReadInt32();
        };
        }
        "#,
    )
    .unwrap();
    fs::write(
        repo_b.join("message_parcel.cpp"),
        r#"
        #include "message_parcel.h"
        namespace OHOS {
        bool MessageParcel::WriteInt32(int value) { return value != 0; }
        int MessageParcel::ReadInt32() { return 7; }
        }
        "#,
    )
    .unwrap();

    let db_a = root.join("repo_a.db");
    let db_b = root.join("repo_b.db");
    let db_merged = root.join("unified.db");
    analyze_repo(&repo_a, &db_a);
    analyze_repo(&repo_b, &db_b);

    // `OHOS::Send`'s edges as (callee, resolution, callee defined).
    let edges = |db: &std::path::Path| -> Vec<(String, String, i64)> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT callee.name, ce.resolution, callee.is_defined FROM call_edges ce \
                 JOIN functions caller ON caller.id = ce.caller_fn_id \
                 JOIN functions callee ON callee.id = ce.callee_fn_id \
                 WHERE caller.name = 'OHOS::Send' ORDER BY callee.name",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    };
    let row = |callee: &str, resolution: &str, defined: i64| {
        (callee.to_string(), resolution.to_string(), defined)
    };

    assert_eq!(
        edges(&db_a),
        [
            row("OHOS::MessageParcel::ReadInt32", "external", 0),
            row("OHOS::MessageParcel::WriteInt32", "external", 0),
        ]
    );

    let report = merge_databases(
        &[&db_a, &db_b],
        &MergeOptions {
            output: db_merged.clone(),
            verbose: false,
        },
    )
    .expect("merge failed");
    assert_eq!(report.cross_repo_calls_resolved, 2);
    assert_eq!(report.external_calls_unresolved, 0);

    assert_eq!(
        edges(&db_merged),
        [
            row("OHOS::MessageParcel::ReadInt32", "direct", 1),
            row("OHOS::MessageParcel::WriteInt32", "direct", 1),
        ]
    );
}

#[test]
fn schema_compatibility_checks_versions_and_required_v7_and_v8_structures() {
    let tmp = tempdir().unwrap();
    let old = tmp.path().join("old-v6.db");
    let conn = Connection::open(&old).unwrap();
    // The old version predates source-dataflow columns and tables.
    conn.execute_batch(
        "CREATE TABLE analysis_run(id INTEGER PRIMARY KEY, schema_version INTEGER);
        INSERT INTO analysis_run VALUES(1,6);
        CREATE TABLE variables(id INTEGER PRIMARY KEY, name TEXT);
        CREATE TABLE flow_nodes(id INTEGER PRIMARY KEY, kind TEXT, label TEXT);",
    )
    .unwrap();
    drop(conn);
    let output = tmp.path().join("merged.db");
    let options = MergeOptions {
        output: output.clone(),
        verbose: false,
    };
    let error = merge_databases(&[&old], &options).unwrap_err().to_string();
    assert!(
        error.contains("database has version 6, expected 7"),
        "{error}"
    );
    assert!(error.contains("re-analyze"), "{error}");
    assert!(!output.exists());
    fs::write(&output, b"existing output").unwrap();
    assert!(merge_databases(&[&old], &options).is_err());
    assert_eq!(fs::read(&output).unwrap(), b"existing output");

    let mut current = Vec::new();
    for i in 0..2 {
        let path = tmp.path().join(format!("current-{i}.db"));
        let conn = Connection::open(&path).unwrap();
        // Reconstruct an earlier v7 layout without additive flow metadata
        // or call-site variable bindings, alongside the current schema.
        let schema = if i == 0 {
            trace_db::TABLES_V7.replace(
                "is_direct INTEGER NOT NULL,\n    callee_var INTEGER,\n    return_dst INTEGER",
                "is_direct INTEGER NOT NULL",
            )
        } else {
            trace_db::SCHEMA_V8.to_owned()
        };
        conn.execute_batch(&schema).unwrap();
        if i == 0 {
            conn.execute_batch(
                "DROP TABLE flow_call_origins; DROP TABLE flow_call_expressions;
                 DROP TABLE flow_parameters; DROP TABLE flow_field_locations;
                 DROP TABLE flow_field_access; DROP TABLE flow_origins;
                 DROP TABLE flow_return_calls; DROP TABLE flow_calls;",
            )
            .unwrap();
            assert!(trace_db::require_source_dataflow_metadata(&conn).is_err());
            assert!(conn.prepare("SELECT callee_var FROM call_sites").is_err());
        }
        conn.execute(
            "INSERT INTO analysis_run VALUES(1,'test',?1,'/src','now','{}')",
            [if i == 0 { 7 } else { trace_db::SCHEMA_VERSION }],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files VALUES(1,?1,'hash',0)",
            [format!("/src/{i}.c")],
        )
        .unwrap();
        conn.execute("INSERT INTO functions(id,name,file_id,line_start,line_end,linkage,signature,is_defined) VALUES(1,?1,1,1,2,'external',?1,1)", [format!("f{i}")]).unwrap();
        drop(conn);
        current.push(path);
    }
    // Every input is checked, including an old database following a valid one.
    assert!(merge_databases(&[&current[0], &old], &options).is_err());
    assert_eq!(fs::read(&output).unwrap(), b"existing output");
    let report = merge_databases(&current, &options).unwrap();
    assert_eq!(report.functions_defined, 2);
    let merged = Connection::open(&output).unwrap();
    let version: i64 = merged
        .query_row("SELECT schema_version FROM analysis_run", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, trace_db::SCHEMA_VERSION);
    let count: i64 = merged
        .query_row("SELECT COUNT(*) FROM functions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    drop(merged);

    // Supported v7 and v8 inputs must both expose the required logical columns.
    for (index, table) in [(0, "call_sites"), (1, "call_sites_data")] {
        let broken = Connection::open(&current[index]).unwrap();
        broken
            .execute_batch(&format!(
                "ALTER TABLE {table} RENAME COLUMN expansion_col TO unavailable_col"
            ))
            .unwrap();
        drop(broken);
        fs::write(&output, b"existing output").unwrap();
        let error = merge_databases(&current, &options).unwrap_err().to_string();
        assert!(
            error.contains("missing trace-merge capability"),
            "{table}: {error}"
        );
        assert!(
            error.contains("call_sites") && error.contains("expansion_col"),
            "{table}: {error}"
        );
        assert!(error.contains("re-analyze"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"existing output");
        // Restore this input so the next iteration checks the other version.
        let restored = Connection::open(&current[index]).unwrap();
        restored
            .execute_batch(&format!(
                "ALTER TABLE {table} RENAME COLUMN unavailable_col TO expansion_col"
            ))
            .unwrap();
        restored
            .prepare("SELECT expansion_col FROM call_sites LIMIT 0")
            .unwrap();
    }
}

#[test]
fn merged_export_reports_dataflow_limitation_before_symbol_lookup() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("flow.c"),
        "int *identity(int *p) { return p; }\n\
         void relay(int *source) {\n\
             int *dest = identity(source);\n\
         }\n\
         int untouched;\n",
    )
    .unwrap();
    let original = tmp.path().join("original.db");
    analyze_repo(&repo, &original);
    let conn = Connection::open(&original).unwrap();
    trace_db::require_source_dataflow_metadata(&conn).unwrap();
    let origins: i64 = conn
        .query_row("SELECT COUNT(*) FROM flow_origins", [], |r| r.get(0))
        .unwrap();
    assert!(origins > 0);
    let bindings: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM call_sites WHERE return_dst IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(bindings > 0, "fresh export has return destination bindings");
    drop(conn);

    let inspect = |db: &std::path::Path, line: &str, col: &str| {
        Command::new(trace_cli_bin())
            .args([
                "inspect",
                db.to_str().unwrap(),
                "dataflow",
                "--file",
                "flow.c",
                "--line",
                line,
                "--col",
                col,
                "--direction",
                "down",
                "--depth",
                "2",
                "--format",
                "json",
            ])
            .output()
            .unwrap()
    };
    let supported = inspect(&original, "2", "17");
    assert!(
        supported.status.success(),
        "{}",
        String::from_utf8_lossy(&supported.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&supported.stdout).unwrap();
    assert_eq!(json["schema"], "dataflow-source-v1");
    assert_eq!(json["direction"], "down");

    let flowless = inspect(&original, "5", "5");
    assert!(!flowless.status.success());
    let error = String::from_utf8_lossy(&flowless.stderr);
    assert!(
        error.contains("untouched") && error.contains("no value-flow node"),
        "{error}"
    );
    assert!(!error.contains("trace-merge"), "{error}");

    let output = tmp.path().join("merged.db");
    merge_databases(
        &[&original],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let merged = Connection::open(&output).unwrap();
    for table in [
        "variables",
        "arg_flow_edges",
        "flow_nodes",
        "flow_edges",
        "flow_origins",
    ] {
        let count: i64 = merged
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "{table} is intentionally not merged");
    }
    let bindings: i64 = merged.query_row("SELECT COUNT(*) FROM call_sites WHERE callee_var IS NOT NULL OR return_dst IS NOT NULL", [], |r| r.get(0)).unwrap();
    assert_eq!(
        bindings, 0,
        "input variable IDs must not leak into merged output"
    );
    drop(merged);
    let unavailable = inspect(&output, "2", "17");
    assert!(!unavailable.status.success());
    let error = String::from_utf8_lossy(&unavailable.stderr);
    for expected in [
        "trace-merge output",
        "PAG flow graphs or provenance",
        "original trace analyze database",
        "combined source tree",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    assert!(!error.contains("no symbols"), "{error}");
}

#[test]
fn execution_contexts_carry_over_with_remapped_ids() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_a.join("a.c"),
        r#"
        void *Worker(void *arg) { return arg; }
        void StartMany(void *ctx, int n) {
            unsigned long tid;
            while (n--) { pthread_create(&tid, 0, Worker, ctx); }
        }
        "#,
    )
    .unwrap();
    fs::write(
        repo_b.join("b.c"),
        r#"
        void *Other(void *arg) { return arg; }
        void StartOnce(void *ctx) {
            unsigned long tid;
            pthread_create(&tid, 0, Other, ctx);
        }
        "#,
    )
    .unwrap();
    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    analyze_repo(&repo_a, &db_a);
    analyze_repo(&repo_b, &db_b);
    let merged = root.join("merged.db");
    merge_databases(
        &[db_a, db_b],
        &MergeOptions {
            output: merged.clone(),
            verbose: false,
        },
    )
    .unwrap();

    let conn = Connection::open(&merged).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT e.kind || ' ' || f.name || ' ' || c.name || ' ' || s.callee_text || ' ' || \
                    a.name || ' ' || e.param_index || ' ' || e.multi_instance || ' ' || \
                    e.self_concurrent \
             FROM execution_contexts e \
             JOIN functions f ON f.id = e.entry_fn_id \
             JOIN call_sites s ON s.id = e.call_site_id \
             JOIN functions c ON c.id = s.caller_fn_id \
             JOIN functions a ON a.id = e.api_fn_id \
             ORDER BY e.id",
        )
        .unwrap();
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            "thread Worker StartMany pthread_create pthread_create 2 loop 1",
            "thread Other StartOnce pthread_create pthread_create 2 unknown 0",
        ]
    );
}

#[test]
fn execution_context_survives_an_absent_callback_edge() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("main.c"), "void *Worker(void *p) { return p; }\nvoid start(void *p) { unsigned long tid; pthread_create(&tid, 0, Worker, p); }\n").unwrap();
    let input = tmp.path().join("input.db");
    analyze_repo(&repo, &input);
    let conn = Connection::open(&input).unwrap();
    // This fixture deliberately removes a referenced edge while retaining
    // the independent context and provenance evidence.
    conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    assert!(
        conn.execute(
            "DELETE FROM call_edges_data WHERE callee_fn_id IN (SELECT entry_fn_id FROM execution_contexts)",
            [],
        )
        .unwrap()
            > 0
    );
    let raw_is_table: bool = conn
        .query_row(
            "SELECT type = 'table' FROM sqlite_schema WHERE name = 'raw_call_edges_data'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if raw_is_table {
        assert!(
            conn.execute(
                "DELETE FROM raw_call_edges_data WHERE callee_fn_id IN (SELECT entry_fn_id FROM execution_contexts)",
                [],
            )
            .unwrap()
                > 0
        );
    }
    trace_db::record_database_identity(&conn).unwrap();
    drop(conn);

    let output = tmp.path().join("merged.db");
    merge_into(&[input], &output);
    let conn = Connection::open(&output).unwrap();
    let entry: String = conn.query_row("SELECT f.name FROM execution_contexts e JOIN functions f ON f.id=e.entry_fn_id WHERE e.kind='thread'", [], |r| r.get(0)).unwrap();
    assert_eq!(
        entry, "Worker",
        "an absent edge keeps the context's original entry"
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM call_edges e JOIN functions f ON f.id=e.callee_fn_id WHERE f.name='Worker'"), 0);
}

/// A callback one repository only declares and another defines: the start
/// edge is re-linked to the definition, and so is the context it starts,
/// whose entry would otherwise stay the declaration, with no body behind
/// it.
#[test]
fn a_context_started_at_a_declared_callback_enters_its_definition() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_a.join("a.c"),
        r#"
        void *Worker(void *arg);
        void Start(void *ctx) {
            unsigned long tid;
            pthread_create(&tid, 0, Worker, ctx);
        }
        "#,
    )
    .unwrap();
    fs::write(
        repo_b.join("b.c"),
        r#"
        void Step(void *arg) {}
        void *Worker(void *arg) { Step(arg); return arg; }
        "#,
    )
    .unwrap();
    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    analyze_repo(&repo_a, &db_a);
    analyze_repo(&repo_b, &db_b);
    let merged = root.join("merged.db");
    merge_databases(
        &[db_a, db_b],
        &MergeOptions {
            output: merged.clone(),
            verbose: false,
        },
    )
    .unwrap();

    let conn = Connection::open(&merged).unwrap();
    let rows: Vec<(String, i64, i64)> = conn
        .prepare(
            "SELECT f.name, f.is_defined, \
                    (SELECT COUNT(*) FROM call_edges ce \
                     WHERE ce.call_site_id = e.call_site_id AND ce.callee_fn_id = e.entry_fn_id) \
             FROM execution_contexts e JOIN functions f ON f.id = e.entry_fn_id ORDER BY e.id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [("Worker".to_string(), 1, 1)],
        "the context enters the definition the start edge was re-linked to"
    );
}

/// Merged rows keep the order `trace analyze` writes: every submitted
/// context by call site, then the IPC handlers, whichever input they come
/// from.
#[test]
fn merged_execution_contexts_list_ipc_handlers_last() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_a.join("a.cpp"),
        r#"
        class IRemoteObject {
        public:
            int SendRequest(int code, void *data, void *reply, void *option);
        };
        IRemoteObject *Remote();
        class IFooStub {
        public:
            int HandleGetInfo(int key) { return key; }
        };
        class IFooProxy {
        public:
            int GetInfo(int key);
        };
        int IFooProxy::GetInfo(int key) {
            Remote()->SendRequest(1, 0, 0, 0);
            return key;
        }
        void *Worker(void *arg) { return arg; }
        void StartA(void *ctx) {
            unsigned long tid;
            pthread_create(&tid, 0, Worker, ctx);
        }
        "#,
    )
    .unwrap();
    fs::write(
        repo_b.join("b.c"),
        r#"
        void *Other(void *arg) { return arg; }
        void StartB(void *ctx) {
            unsigned long tid;
            pthread_create(&tid, 0, Other, ctx);
        }
        "#,
    )
    .unwrap();
    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    analyze_repo(&repo_a, &db_a);
    analyze_repo(&repo_b, &db_b);
    let merged = root.join("merged.db");
    merge_databases(
        &[db_a, db_b],
        &MergeOptions {
            output: merged.clone(),
            verbose: false,
        },
    )
    .unwrap();

    let conn = Connection::open(&merged).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT e.kind || ' ' || f.name FROM execution_contexts e \
             JOIN functions f ON f.id = e.entry_fn_id ORDER BY e.id",
        )
        .unwrap();
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            "thread Worker",
            "thread Other",
            "ipc_handler IFooStub::HandleGetInfo",
        ]
    );
}

/// `execution_contexts` is an additive v7 table: an input exported before it
/// existed still merges, contributes no rows and is named in a merge-stage
/// diagnostic; an input that has the table must have every column the
/// merger reads.
#[test]
fn execution_contexts_are_optional_in_v7_inputs_and_validated_when_present() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("a.c"),
        r#"
        void *Worker(void *arg) { return arg; }
        void Start(void *ctx) {
            unsigned long tid;
            pthread_create(&tid, 0, Worker, ctx);
        }
        "#,
    )
    .unwrap();
    let current = root.join("current.db");
    analyze_repo(&repo, &current);
    let earlier = root.join("earlier.db");
    empty_merge_input(&earlier);
    Connection::open(&earlier)
        .unwrap()
        .execute_batch("DROP TABLE execution_contexts")
        .unwrap();

    let output = root.join("merged.db");
    let options = MergeOptions {
        output: output.clone(),
        verbose: false,
    };
    let report = merge_databases(&[&current, &earlier], &options).unwrap();
    let missing: Vec<_> = report
        .warnings
        .iter()
        .filter(|w| w.kind == WarningKind::MissingExecutionContexts)
        .collect();
    assert_eq!(missing.len(), 1, "{:?}", report.warnings);
    assert!(
        missing[0].message.contains("earlier.db") && missing[0].message.contains("re-analyze"),
        "{}",
        missing[0].message
    );
    let merged = Connection::open(&output).unwrap();
    let stage: String = merged
        .query_row(
            "SELECT json_extract(options_json, '$.stage') FROM analysis_run",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stage, "merge");
    let rows: Vec<String> = merged
        .prepare(
            "SELECT e.kind || ' ' || f.name FROM execution_contexts e \
             JOIN functions f ON f.id = e.entry_fn_id ORDER BY e.id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        ["thread Worker"],
        "the current input's rows carry over"
    );
    let diagnostics: i64 = merged
        .query_row(
            "SELECT COUNT(*) FROM diagnostics WHERE stage = 'merge' \
             AND message LIKE '%execution_contexts%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diagnostics, 1);
    drop(merged);

    // A nominal v7 input whose table lacks a column the merger reads is
    // rejected before any output is replaced.
    Connection::open(&current)
        .unwrap()
        .execute_batch("ALTER TABLE execution_contexts RENAME COLUMN multi_instance TO other")
        .unwrap();
    fs::write(&output, b"existing output").unwrap();
    let error = merge_databases(&[&current], &options)
        .unwrap_err()
        .to_string();
    assert!(error.contains("missing trace-merge capability"), "{error}");
    assert!(
        error.contains("execution_contexts") && error.contains("multi_instance"),
        "{error}"
    );
    assert!(error.contains("re-analyze"), "{error}");
    assert_eq!(fs::read(&output).unwrap(), b"existing output");
}

/// The model naming a context is carried over, an override entry's too; the
/// receiver variable is not, as no variable is.
#[test]
fn merged_execution_contexts_keep_their_model() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let repo_a = root.join("repo_a");
    let repo_b = root.join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::write(
        repo_a.join("a.cpp"),
        r#"
        namespace OHOS {
        void Job() {}
        void Post(AppExecFwk::EventHandler *handler) { handler->PostTask(Job); }
        }
        "#,
    )
    .unwrap();
    fs::write(
        repo_b.join("b.cpp"),
        r#"
        namespace OHOS {
        class Recipient : public IRemoteObject::DeathRecipient {
        public:
            void OnRemoteDied(const wptr<IRemoteObject> &remote) override {}
        };
        }
        "#,
    )
    .unwrap();
    let db_a = root.join("a.db");
    let db_b = root.join("b.db");
    analyze_repo(&repo_a, &db_a);
    analyze_repo(&repo_b, &db_b);
    let merged = root.join("merged.db");
    merge_databases(
        &[db_a, db_b],
        &MergeOptions {
            output: merged.clone(),
            verbose: false,
        },
    )
    .unwrap();

    let conn = Connection::open(&merged).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT e.kind || ' ' || f.name || ' ' || e.model || ' ' || \
                    ifnull(e.receiver_var_id, 'NULL') \
             FROM execution_contexts e \
             JOIN functions f ON f.id = e.entry_fn_id ORDER BY e.id",
        )
        .unwrap();
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            "serial_task OHOS::Job OHOS::AppExecFwk::EventHandler::PostTask NULL",
            "ipc_handler OHOS::Recipient::OnRemoteDied \
             OHOS::IRemoteObject::DeathRecipient::OnRemoteDied NULL",
        ]
    );
}

/// `trace analyze repo -o db ARGS…` with the workspace's own CLI.
pub(super) fn analyze_repo_with(
    repo: &std::path::Path,
    db: &std::path::Path,
    args: &[&std::ffi::OsStr],
) {
    let status = Command::new(trace_cli_bin())
        .arg("analyze")
        .arg(repo)
        .arg("-o")
        .arg(db)
        .args(args)
        .status()
        .expect("failed to run trace analyze");
    assert!(status.success(), "trace analyze {}", repo.display());
}

/// One repository per `(name, file, source, sequenced)`, analysed into
/// `<name>.db`, `--sequencing` when asked.
fn sequencing_inputs(
    root: &std::path::Path,
    repos: &[(&str, &str, &str, bool)],
) -> Vec<std::path::PathBuf> {
    repos
        .iter()
        .map(|&(name, file, source, sequenced)| {
            let repo = root.join(name);
            fs::create_dir_all(&repo).unwrap();
            fs::write(repo.join(file), source).unwrap();
            let db = root.join(format!("{name}.db"));
            let flag = [std::ffi::OsStr::new("--sequencing")];
            analyze_repo_with(&repo, &db, if sequenced { &flag } else { &[] });
            db
        })
        .collect()
}

fn merge_into(inputs: &[std::path::PathBuf], output: &std::path::Path) -> trace_merge::MergeReport {
    merge_databases(
        inputs,
        &MergeOptions {
            output: output.to_path_buf(),
            verbose: false,
        },
    )
    .unwrap()
}

fn sequencing_marker(conn: &Connection) -> serde_json::Value {
    let options: String = conn
        .query_row("SELECT options_json FROM analysis_run", [], |r| r.get(0))
        .unwrap();
    serde_json::from_str::<serde_json::Value>(&options).unwrap()["call_sequencing"].clone()
}

/// The callees of `function`'s call events, in event order.
fn event_callees(conn: &Connection, function: &str) -> Vec<String> {
    conn.prepare(
        "SELECT s.callee_text FROM cfg_events e JOIN cfg_functions c ON c.id = e.cfg_id \
         JOIN functions f ON f.id = c.fn_id JOIN cfg_event_sites es ON es.event_id = e.id \
         JOIN call_sites s ON s.id = es.call_site_id WHERE f.name = ?1 ORDER BY e.id",
    )
    .unwrap()
    .query_map([function], |r| r.get(0))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// `function`'s immediate sequenced-before pairs, as `a<b` by callee.
fn event_order(conn: &Connection, function: &str) -> Vec<String> {
    let callee = "(SELECT s.callee_text FROM cfg_event_sites es \
                  JOIN call_sites s ON s.id = es.call_site_id WHERE es.event_id = {} LIMIT 1)";
    conn.prepare(&format!(
        "SELECT {} || '<' || {} FROM cfg_event_order o JOIN cfg_events e ON e.id = o.event_id \
         JOIN cfg_functions c ON c.id = e.cfg_id JOIN functions f ON f.id = c.fn_id \
         WHERE f.name = ?1 ORDER BY o.event_id, o.next_event_id",
        callee.replace("{}", "o.event_id"),
        callee.replace("{}", "o.next_event_id"),
    ))
    .unwrap()
    .query_map([function], |r| r.get(0))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Rows that name something outside their own graph or function: an event
/// site of another caller, an event or edge across graphs.
fn misattributed_cfg_rows(conn: &Connection) -> i64 {
    count(
        conn,
        "SELECT (SELECT COUNT(*) FROM cfg_event_sites es JOIN cfg_events e ON e.id = es.event_id \
                 JOIN cfg_functions c ON c.id = e.cfg_id JOIN call_sites s ON s.id = es.call_site_id \
                 WHERE s.caller_fn_id != c.fn_id) \
              + (SELECT COUNT(*) FROM cfg_events e JOIN cfg_blocks b ON b.id = e.block_id \
                 WHERE b.cfg_id != e.cfg_id) \
              + (SELECT COUNT(*) FROM cfg_edges g JOIN cfg_blocks s ON s.id = g.src_block \
                 JOIN cfg_blocks d ON d.id = g.dst_block WHERE s.cfg_id != d.cfg_id) \
              + (SELECT COUNT(*) FROM cfg_functions c JOIN cfg_blocks b ON b.id = c.entry_block \
                 WHERE b.cfg_id != c.id)",
    )
}

const CFG_TABLES: [&str; 7] = [
    "cfg_functions",
    "cfg_blocks",
    "cfg_edges",
    "cfg_events",
    "cfg_event_sites",
    "cfg_event_order",
    "cfg_gaps",
];

fn cfg_dump(conn: &Connection) -> Vec<String> {
    CFG_TABLES
        .iter()
        .flat_map(|table| {
            conn.prepare(&format!("SELECT * FROM {table}"))
                .unwrap()
                .query_map([], |r| {
                    let row: Vec<String> = (0..r.as_ref().column_count())
                        .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                        .collect();
                    Ok(format!("{table} {}", row.join(",")))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        })
        .collect()
}

const ORDERED: &str =
    "void a(void); void b(void); void c(void);\nvoid run(void) { a(); b(); c(); }\n";
const OTHER: &str = "void x(void); void y(void);\nvoid other(void) { x(); y(); }\n";

#[test]
fn sequenced_inputs_merge_into_a_complete_call_order() {
    let tmp = tempdir().unwrap();
    let inputs = sequencing_inputs(
        tmp.path(),
        &[
            ("repo_a", "a.c", ORDERED, true),
            ("repo_b", "b.c", OTHER, true),
        ],
    );
    let output = tmp.path().join("merged.db");
    let report = merge_into(&inputs, &output);
    assert!(
        !report
            .warnings
            .iter()
            .any(|w| w.kind == WarningKind::MissingSequencing),
        "{:?}",
        report.warnings
    );
    let conn = Connection::open(&output).unwrap();
    assert_eq!(sequencing_marker(&conn), serde_json::json!(true));
    assert_eq!(event_callees(&conn, "run"), ["a", "b", "c"]);
    assert_eq!(event_order(&conn, "run"), ["a<b", "b<c"]);
    assert_eq!(event_callees(&conn, "other"), ["x", "y"]);
    assert_eq!(event_order(&conn, "other"), ["x<y"]);
    assert_eq!(misattributed_cfg_rows(&conn), 0);
    let units: Vec<String> = conn
        .prepare(
            "SELECT u.path FROM cfg_functions c JOIN files u ON u.id = c.tu_file_id \
             JOIN functions f ON f.id = c.fn_id ORDER BY f.name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        units.len() == 2 && units[0].ends_with("b.c") && units[1].ends_with("a.c"),
        "each graph keeps the unit it was lowered in: {units:?}"
    );
    let inputs_total: i64 = inputs
        .iter()
        .map(|db| {
            count(
                &Connection::open(db).unwrap(),
                "SELECT COUNT(*) FROM cfg_events",
            )
        })
        .sum();
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM cfg_events"),
        inputs_total
    );
    let capability = trace_db::require_sequencing(&conn).unwrap();
    assert!(capability == trace_db::SequencingMarker::Complete && capability.notice().is_none());

    // Merging again gives the same rows.
    let again = tmp.path().join("again.db");
    merge_into(&inputs, &again);
    assert_eq!(
        cfg_dump(&Connection::open(&again).unwrap()),
        cfg_dump(&conn)
    );
}

#[test]
fn mixed_inputs_merge_into_partial_sequencing_with_a_diagnostic() {
    let tmp = tempdir().unwrap();
    let inputs = sequencing_inputs(
        tmp.path(),
        &[
            ("repo_a", "a.c", ORDERED, true),
            ("plain", "b.c", OTHER, false),
        ],
    );
    let output = tmp.path().join("merged.db");
    let report = merge_into(&inputs, &output);
    let missing: Vec<_> = report
        .warnings
        .iter()
        .filter(|w| w.kind == WarningKind::MissingSequencing)
        .collect();
    assert_eq!(missing.len(), 1, "{:?}", report.warnings);
    assert!(
        missing[0].message.contains("plain.db") && missing[0].message.contains("--sequencing"),
        "{}",
        missing[0].message
    );
    let conn = Connection::open(&output).unwrap();
    assert_eq!(sequencing_marker(&conn), serde_json::json!("partial"));
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM diagnostics WHERE stage = 'merge' AND severity = 'info' \
             AND message LIKE '%plain.db%--sequencing%'"
        ),
        1
    );
    assert_eq!(event_callees(&conn, "run"), ["a", "b", "c"]);
    assert!(event_callees(&conn, "other").is_empty());
    let capability = trace_db::require_sequencing(&conn).unwrap();
    assert_eq!(capability, trace_db::SequencingMarker::Partial);
    assert!(capability.notice().unwrap().contains("partial"));
    // `inspect sequence` reads the merged graph and says it is partial.
    let run = trace_db::resolve_function_target(&conn, Some("run"), None, None).unwrap();
    let graph = trace_db::sequence_graph(
        &conn,
        &trace_db::SequenceScope::Function {
            function: trace_db::FunctionRowId(run.id),
            file: None,
        },
        &Default::default(),
    )
    .unwrap();
    assert_eq!(graph.capability, "partial");
    let text = trace_db::render_sequence(&graph, trace_db::RenderFormat::Text).unwrap();
    assert!(text.contains("note: call sequencing is partial"), "{text}");
    let a = text.find("a()").expect(&text);
    let b = text.find("b()").expect(&text);
    let c = text.find("c()").expect(&text);
    assert!(a < b && b < c, "{text}");
}

#[test]
fn unsequenced_inputs_merge_without_call_order() {
    let tmp = tempdir().unwrap();
    let inputs = sequencing_inputs(
        tmp.path(),
        &[
            ("repo_a", "a.c", ORDERED, false),
            ("repo_b", "b.c", OTHER, false),
        ],
    );
    let output = tmp.path().join("merged.db");
    let report = merge_into(&inputs, &output);
    assert!(
        !report
            .warnings
            .iter()
            .any(|w| w.kind == WarningKind::MissingSequencing),
        "nothing to diagnose when no input is sequenced: {:?}",
        report.warnings
    );
    let conn = Connection::open(&output).unwrap();
    assert_eq!(sequencing_marker(&conn), serde_json::json!(false));
    assert!(cfg_dump(&conn).is_empty());
    // Kind strings are interned only for a sequenced merge.
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM strings WHERE text = 'fallthrough'"
        ),
        0
    );
    assert!(trace_db::require_sequencing(&conn).is_err());
}

/// `repo_a` and `repo_b`, each including `include/common.h` (`header`) and
/// calling its `common`, analysed `--sequencing` with each repo's extra args.
fn header_inputs(
    root: &std::path::Path,
    header: &str,
    args: [&[&str]; 2],
) -> Vec<std::path::PathBuf> {
    let include = root.join("include");
    fs::create_dir_all(&include).unwrap();
    fs::write(include.join("common.h"), header).unwrap();
    let mut inputs = Vec::new();
    for (name, extra) in ["repo_a", "repo_b"].into_iter().zip(args) {
        let repo = root.join(name);
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            format!("#include \"common.h\"\nint {name}_run() {{ return common(); }}\n"),
        )
        .unwrap();
        let db = root.join(format!("{name}.db"));
        let mut all = vec![
            "--sequencing".as_ref(),
            "--include".as_ref(),
            include.as_os_str(),
        ];
        all.extend(extra.iter().map(std::ffi::OsStr::new));
        analyze_repo_with(&repo, &db, &all);
        assert_eq!(
            count(
                &Connection::open(&db).unwrap(),
                "SELECT COUNT(*) FROM cfg_functions c JOIN functions f ON f.id = c.fn_id \
                 WHERE f.name = 'common'"
            ),
            1
        );
        inputs.push(db);
    }
    inputs
}

#[test]
fn a_header_body_merged_from_several_inputs_keeps_one_graph_with_every_inputs_sites() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let inputs = header_inputs(
        root,
        "int local();\ninline int common() { local(); return local(); }\n",
        [&[], &[]],
    );
    let output = root.join("merged.db");
    let report = merge_into(&inputs, &output);
    assert!(report.header_functions_deduped >= 1, "{report:?}");
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM functions WHERE name = 'common'"
        ),
        1,
        "the body is one merged function"
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM cfg_functions c JOIN functions f ON f.id = c.fn_id \
             WHERE f.name = 'common'"
        ),
        1,
        "one graph for the one merged body"
    );
    // The kept graph's two events each list the first input's site, then
    // the second input's copy of it.
    let first_input_sites = count(
        &Connection::open(&inputs[0]).unwrap(),
        "SELECT COUNT(*) FROM call_sites",
    );
    let sites: Vec<(i64, i64, bool)> = conn
        .prepare(
            "SELECT e.id, es.ordinal, es.call_site_id > ?1 FROM cfg_event_sites es \
             JOIN cfg_events e ON e.id = es.event_id JOIN cfg_functions c ON c.id = e.cfg_id \
             JOIN functions f ON f.id = c.fn_id WHERE f.name = 'common' \
             ORDER BY e.id, es.ordinal",
        )
        .unwrap()
        .query_map([first_input_sites], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let from_second: Vec<bool> = sites.iter().map(|s| s.2).collect();
    assert_eq!(from_second, [false, true, false, true], "{sites:?}");
    assert_eq!(event_callees(&conn, "common"), ["local"; 4]);
    assert_eq!(misattributed_cfg_rows(&conn), 0);
}

/// Two inputs sharing `invoke`'s header body but passing it different
/// callbacks keep one graph whose call event lists both inputs' sites, so
/// the query follows each input's callback.
#[test]
fn a_header_body_merged_alike_keeps_every_inputs_call_targets() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let include = root.join("include");
    fs::create_dir_all(&include).unwrap();
    fs::write(
        include.join("common.h"),
        "inline void invoke(void (*cb)()) { cb(); }\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for name in ["a", "b"] {
        let repo = root.join(format!("repo_{name}"));
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            format!(
                "#include \"common.h\"\nvoid mark_{name}();\n\
                 void cb_{name}() {{ mark_{name}(); }}\n\
                 void run_{name}() {{ invoke(cb_{name}); }}\n"
            ),
        )
        .unwrap();
        let db = root.join(format!("repo_{name}.db"));
        analyze_repo_with(
            &repo,
            &db,
            &[
                "--sequencing".as_ref(),
                "--include".as_ref(),
                include.as_os_str(),
            ],
        );
        inputs.push(db);
    }
    let output = root.join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM cfg_functions c JOIN functions f ON f.id = c.fn_id \
             WHERE f.name = 'invoke'"
        ),
        1,
        "one body compiled alike is one graph"
    );
    // The call edges keep both callbacks ...
    let targets: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT g.name FROM call_edges ce JOIN functions f ON f.id = ce.caller_fn_id \
             JOIN functions g ON g.id = ce.callee_fn_id WHERE f.name = 'invoke' ORDER BY g.name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(targets, ["cb_a", "cb_b"]);
    // ... and so does the one event, primary first.
    assert_eq!(event_callees(&conn, "invoke"), ["cb", "cb"]);
    assert_eq!(misattributed_cfg_rows(&conn), 0);
    let invoke = trace_db::resolve_function_target(&conn, Some("invoke"), None, None).unwrap();
    let graph = trace_db::sequence_graph(
        &conn,
        &trace_db::SequenceScope::Function {
            function: trace_db::FunctionRowId(invoke.id),
            file: None,
        },
        &Default::default(),
    )
    .unwrap();
    let frames: Vec<&str> = graph.frames.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        frames,
        ["invoke", "cb_a", "cb_b"],
        "both callbacks are followed"
    );

    // Merging again gives the same rows.
    let again = root.join("again.db");
    merge_into(&inputs, &again);
    assert_eq!(
        cfg_dump(&Connection::open(&again).unwrap()),
        cfg_dump(&conn)
    );
}

/// A header body the inputs compile differently is kept once per distinct
/// graph, as `trace analyze` keeps configuration variants.
#[test]
fn a_header_body_compiled_differently_keeps_a_variant_per_input() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let inputs = header_inputs(
        root,
        "int local();\nint other();\ninline int common() {\n#ifdef MODE_B\n  other();\n#endif\n  return local();\n}\n",
        [&[], &["-D", "MODE_B"]],
    );
    let output = root.join("merged.db");
    let report = merge_into(&inputs, &output);
    assert!(report.header_functions_deduped >= 1, "{report:?}");
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM functions WHERE name = 'common'"
        ),
        1,
        "the body is one merged function"
    );
    let variants: Vec<(i64, i64)> = conn
        .prepare(
            "SELECT c.variant, (SELECT COUNT(*) FROM cfg_events e WHERE e.cfg_id = c.id) \
             FROM cfg_functions c JOIN functions f ON f.id = c.fn_id \
             WHERE f.name = 'common' ORDER BY c.id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(variants, [(0, 1), (1, 2)], "one variant per distinct body");
    assert_eq!(event_callees(&conn, "common"), ["local", "other", "local"]);
    assert_eq!(misattributed_cfg_rows(&conn), 0);
}

/// Swap the ids of two `call_sites` rows everywhere an input names them.
fn swap_call_site_ids(conn: &Connection, a: i64, b: i64) {
    let columns: Vec<(String, String)> = conn
        .prepare(
            "SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p \
             WHERE m.type = 'table' AND (p.name = 'call_site_id' \
               OR (m.name = 'call_sites_data' AND p.name = 'id'))",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    for (table, column) in columns {
        for (from, to) in [(a, -1), (b, a), (-1, b)] {
            conn.execute(
                &format!("UPDATE {table} SET {column} = ?2 WHERE {column} = ?1"),
                [from, to],
            )
            .unwrap();
        }
    }
}

/// Two inputs compiling one header body alike, whose call-site ids for
/// the alternatives of one dispatch are numbered differently, keep one
/// graph: a graph reads back in its written site order, not by id.
#[test]
fn a_body_whose_site_ids_are_numbered_differently_keeps_one_graph() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let inputs = header_inputs(
        root,
        "struct Base { virtual int f(); };\n\
         struct D1 : Base { int f() override { return 1; } };\n\
         struct D2 : Base { int f() override { return 2; } };\n\
         Base *get();\n\
         inline int common() { return get()->f(); }\n",
        [&[], &[]],
    );
    let b = Connection::open(&inputs[1]).unwrap();
    let overrides: Vec<i64> = b
        .prepare(
            "SELECT s.id FROM call_sites s JOIN functions f ON f.id = s.caller_fn_id \
             WHERE f.name = 'common' AND s.callee_text IN ('D1::f', 'D2::f') ORDER BY s.id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(overrides.len(), 2, "the dispatch has two overrides");
    let one_event: i64 = b
        .query_row(
            "SELECT COUNT(DISTINCT event_id) FROM cfg_event_sites WHERE call_site_id IN (?1, ?2)",
            [overrides[0], overrides[1]],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(one_event, 1, "both overrides are alternatives of one event");
    swap_call_site_ids(&b, overrides[0], overrides[1]);
    drop(b);
    let output = root.join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM cfg_functions c JOIN functions f ON f.id = c.fn_id \
             WHERE f.name = 'common'"
        ),
        1,
        "one body compiled alike is one graph"
    );
    let callees: Vec<String> = conn
        .prepare(
            "SELECT s.callee_text FROM cfg_event_sites es JOIN call_sites s ON s.id = es.call_site_id \
             JOIN cfg_events e ON e.id = es.event_id JOIN cfg_functions c ON c.id = e.cfg_id \
             JOIN functions f ON f.id = c.fn_id WHERE f.name = 'common' \
             ORDER BY e.id, es.ordinal",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        callees,
        ["get", "get", "Base::f", "D1::f", "D2::f", "Base::f", "D1::f", "D2::f"],
        "primary first, each input's records in its written order"
    );
}

#[test]
fn an_event_whose_sites_were_not_carried_is_spliced_out() {
    let tmp = tempdir().unwrap();
    let inputs = sequencing_inputs(tmp.path(), &[("repo_a", "a.c", ORDERED, true)]);
    // An input whose `b()` site is gone (the tables are read as written).
    let input = Connection::open(&inputs[0]).unwrap();
    input
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM call_edges_data WHERE call_site_id IN
               (SELECT id FROM call_sites WHERE callee_text = 'b');
             DELETE FROM call_sites_data WHERE id IN
               (SELECT id FROM call_sites WHERE callee_text = 'b');",
        )
        .unwrap();
    let b_line: i64 = input
        .query_row(
            "SELECT e.line FROM cfg_events e WHERE NOT EXISTS \
             (SELECT 1 FROM cfg_event_sites es JOIN call_sites s ON s.id = es.call_site_id \
              WHERE es.event_id = e.id)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(input);
    let output = tmp.path().join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(&output).unwrap();
    assert_eq!(event_callees(&conn, "run"), ["a", "c"]);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM cfg_events"),
        2,
        "no event is left without a site"
    );
    assert_eq!(event_order(&conn, "run"), ["a<c"]);
    let gap: (String, Option<i64>, Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT k.text, g.line, g.first_event, g.last_event FROM cfg_gaps g \
             JOIN strings k ON k.id = g.kind_id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(gap, ("omitted_sites".into(), Some(b_line), None, None));
    let coverage: String = conn
        .query_row(
            "SELECT k.text FROM cfg_functions c JOIN strings k ON k.id = c.coverage_id",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(coverage, "partial");
}

/// An input with more graphs than one read takes: every graph is carried,
/// in id order, the same on every merge.
#[test]
fn graphs_are_carried_across_read_chunks() {
    let tmp = tempdir().unwrap();
    let functions = 1100;
    let mut source = String::from("void a(void); void b(void);\n");
    for i in 0..functions {
        source.push_str(&format!("void f{i}(void) {{ a(); b(); }}\n"));
    }
    let inputs = sequencing_inputs(
        tmp.path(),
        &[
            ("repo_a", "a.c", &source, true),
            ("repo_b", "b.c", ORDERED, true),
        ],
    );
    let output = tmp.path().join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM cfg_functions"),
        functions + 1
    );
    assert_eq!(event_order(&conn, "f1099"), ["a<b"]);
    assert_eq!(event_order(&conn, "run"), ["a<b", "b<c"]);
    assert_eq!(misattributed_cfg_rows(&conn), 0);
    let again = tmp.path().join("again.db");
    merge_into(&inputs, &again);
    assert_eq!(
        cfg_dump(&Connection::open(&again).unwrap()),
        cfg_dump(&conn)
    );
}

/// A graph row naming a file its input does not list is an error naming
/// the input, as a call site naming one is, never a panic.
#[test]
fn a_cfg_row_naming_an_unknown_file_is_an_error() {
    for update in [
        "UPDATE cfg_events SET file_id = 9999 WHERE id = (SELECT MIN(id) FROM cfg_events)",
        "UPDATE cfg_events SET expansion_file_id = 9999, expansion_line = 1, expansion_col = 1 \
         WHERE id = (SELECT MIN(id) FROM cfg_events)",
        "UPDATE cfg_blocks SET file_id = 9999, line = 1, col = 1 \
         WHERE id = (SELECT MIN(id) FROM cfg_blocks)",
    ] {
        let tmp = tempdir().unwrap();
        let inputs = sequencing_inputs(tmp.path(), &[("repo_a", "a.c", ORDERED, true)]);
        let input = Connection::open(&inputs[0]).unwrap();
        input.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        input.execute(update, []).unwrap();
        drop(input);
        let error = merge_databases(
            &inputs,
            &MergeOptions {
                output: tmp.path().join("merged.db"),
                verbose: false,
            },
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("9999") && error.contains("repo_a.db"),
            "{update}: {error}"
        );
    }
}

#[test]
fn a_sequenced_input_must_have_every_cfg_column() {
    let tmp = tempdir().unwrap();
    let inputs = sequencing_inputs(tmp.path(), &[("repo_a", "a.c", ORDERED, true)]);
    Connection::open(&inputs[0])
        .unwrap()
        .execute_batch("ALTER TABLE cfg_events RENAME COLUMN expansion_col TO other")
        .unwrap();
    let output = tmp.path().join("merged.db");
    fs::write(&output, b"existing output").unwrap();
    let error = merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("missing trace-merge capability"), "{error}");
    assert!(
        error.contains("cfg_events") && error.contains("expansion_col"),
        "{error}"
    );
    assert_eq!(fs::read(&output).unwrap(), b"existing output");
}

/// A merged input lists another input's copy of a header body's call as
/// an alternative of its event: merging it again with a third input keeps
/// one graph, as merging the three inputs at once does, and the query
/// follows each callback once.
#[test]
fn re_merging_keeps_alternative_sites_one_event() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let include = root.join("include");
    fs::create_dir_all(&include).unwrap();
    fs::write(
        include.join("common.h"),
        "inline void common(void (*cb)()) { cb(); }\n",
    )
    .unwrap();
    let mut inputs = Vec::new();
    for name in ["a", "b", "c"] {
        let repo = root.join(format!("repo_{name}"));
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            repo.join("main.cpp"),
            format!(
                "#include \"common.h\"\nvoid mark_{name}();\n\
                 void cb_{name}() {{ mark_{name}(); }}\n\
                 void run_{name}() {{ common(cb_{name}); }}\n"
            ),
        )
        .unwrap();
        let db = root.join(format!("repo_{name}.db"));
        analyze_repo_with(
            &repo,
            &db,
            &[
                "--sequencing".as_ref(),
                "--include".as_ref(),
                include.as_os_str(),
            ],
        );
        inputs.push(db);
    }
    let graphs = "SELECT COUNT(*) FROM cfg_functions c JOIN functions f ON f.id = c.fn_id \
                  WHERE f.name = 'common'";
    let flat = root.join("flat.db");
    merge_into(&inputs, &flat);
    let flat = Connection::open(&flat).unwrap();
    assert_eq!(count(&flat, graphs), 1);

    let ab = root.join("ab.db");
    merge_into(&inputs[..2], &ab);
    let nested = root.join("nested.db");
    merge_into(&[ab, inputs[2].clone()], &nested);
    let conn = Connection::open(&nested).unwrap();
    assert_eq!(count(&conn, graphs), count(&flat, graphs));
    assert_eq!(event_callees(&conn, "common"), ["cb", "cb", "cb"]);
    assert_eq!(misattributed_cfg_rows(&conn), 0);
    let common = trace_db::resolve_function_target(&conn, Some("common"), None, None).unwrap();
    let graph = trace_db::sequence_graph(
        &conn,
        &trace_db::SequenceScope::Function {
            function: trace_db::FunctionRowId(common.id),
            file: None,
        },
        &Default::default(),
    )
    .unwrap();
    let frames: Vec<&str> = graph.frames.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(frames, ["common", "cb_a", "cb_b", "cb_c"]);
}

fn analyze_datashare_repo(repo: &std::path::Path, db: &std::path::Path) {
    let models = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/ipc_datashare/models.toml");
    analyze_repo_with(repo, db, &["--models".as_ref(), models.as_os_str()]);
}

const DATASHARE_MEDIA_SOURCE: &str = r#"
namespace OHOS { namespace DataShare {
class DataShareHelper { public: int OpenFile(int); };
class DataShareStub { public: virtual int OpenFile(int) = 0; };
class MediaStubImpl : public DataShareStub {
public: int OpenFile(int x) override { return x; }
};
}}
int OpenAsset(OHOS::DataShare::DataShareHelper *h) { return h->OpenFile(1); }
"#;

fn ipc_targets(conn: &Connection) -> Vec<(String, String, bool)> {
    conn.prepare(
        "SELECT caller.name, callee.name, e.call_site_id IS NULL
         FROM call_edges e JOIN functions caller ON caller.id=e.caller_fn_id
         JOIN functions callee ON callee.id=e.callee_fn_id
         WHERE e.resolution='ipc' ORDER BY caller.name, callee.name",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

#[test]
fn single_input_merge_preserves_idl_ipc_edges() {
    let scratch = tempdir().unwrap();
    for (fixture, expected_count) in [("idl_basic", 1), ("idl_hdi", 4)] {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(fixture);
        let input = scratch.path().join(format!("{fixture}.db"));
        let output = scratch.path().join(format!("{fixture}-merged.db"));
        analyze_repo(&repo, &input);
        let before = ipc_targets(&Connection::open(&input).unwrap());
        assert_eq!(before.len(), expected_count, "{fixture}");
        merge_into(&[input], &output);
        assert_eq!(
            ipc_targets(&Connection::open(output).unwrap()),
            before,
            "{fixture}"
        );
    }
}

#[test]
fn merge_preserves_unresolved_summary_senders_alone_and_with_unrelated_input() {
    let scratch = tempdir().unwrap();
    let inputs = sequencing_inputs(
        scratch.path(),
        &[
            ("media", "main.cpp", DATASHARE_MEDIA_SOURCE, false),
            (
                "unrelated",
                "main.cpp",
                "int unrelated() { return 1; }",
                false,
            ),
        ],
    );
    assert!(ipc_targets(&Connection::open(&inputs[0]).unwrap()).is_empty());
    analyze_datashare_repo(&scratch.path().join("media"), &inputs[0]);
    let before = ipc_targets(&Connection::open(&inputs[0]).unwrap());
    assert_eq!(before.len(), 1);
    assert!(before[0].2, "IPC source call site must be NULL");
    for count in [1, 2] {
        let output = scratch.path().join(format!("merged-{count}.db"));
        merge_into(&inputs[..count], &output);
        let conn = Connection::open(output).unwrap();
        assert_eq!(ipc_targets(&conn), before, "input count={count}");
        assert_eq!(count_reachable_media_stubs(&conn), 1);
    }
}

fn count_reachable_media_stubs(conn: &Connection) -> i64 {
    count(conn, "WITH RECURSIVE reachable(id) AS (SELECT id FROM functions WHERE name='OpenAsset' AND is_defined=1 UNION SELECT e.callee_fn_id FROM call_edges e JOIN reachable r ON r.id=e.caller_fn_id) SELECT count(*) FROM functions f JOIN reachable r ON r.id=f.id WHERE f.name='OHOS::DataShare::MediaStubImpl::OpenFile' AND f.is_defined=1")
}

#[test]
fn merge_rekeys_summary_ipc_callers_to_all_reachable_sender_definitions() {
    let scratch = tempdir().unwrap();
    let root = scratch.path();
    let media = root.join("media");
    let framework = root.join("framework");
    fs::create_dir(&media).unwrap();
    fs::create_dir(&framework).unwrap();
    fs::write(media.join("main.cpp"), DATASHARE_MEDIA_SOURCE).unwrap();
    fs::write(framework.join("helper.cpp"), "namespace OHOS { namespace DataShare { class DataShareProxy { public: int OpenFile(int); }; class DataShareHelper { public: int OpenFile(int); DataShareProxy *proxy_; }; int DataShareHelper::OpenFile(int x) { return proxy_->OpenFile(x); } }}").unwrap();
    fs::copy(framework.join("helper.cpp"), framework.join("other.cpp")).unwrap();
    let m = root.join("m.db");
    let f = root.join("f.db");
    let out = root.join("out.db");
    analyze_datashare_repo(&media, &m);
    analyze_repo(&framework, &f);
    merge_databases(
        &[m, f],
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let c = Connection::open(&out).unwrap();
    assert_eq!(count_reachable_media_stubs(&c), 1);
    let bridges: i64 = c.query_row("SELECT count(*) FROM call_edges e JOIN functions caller ON caller.id=e.caller_fn_id WHERE e.resolution='ipc' AND e.call_site_id IS NULL AND caller.name='OHOS::DataShare::DataShareHelper::OpenFile' AND caller.is_defined=1", [], |r|r.get(0)).unwrap();
    assert_eq!(
        bridges, 2,
        "every reachable sender binding retains the summary"
    );
}

fn cross_ipc_fixture(part: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/ipc_cross_repo")
        .join(part)
}

fn named_edges(db: &std::path::Path) -> std::collections::BTreeSet<(String, String, String)> {
    let c = Connection::open(db).unwrap();
    let edges = c.prepare("SELECT a.name,b.name,e.resolution FROM call_edges e JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id")
        .unwrap().query_map([],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap()
        .collect::<Result<_,_>>().unwrap();
    edges
}

#[test]
fn separate_repositories_restore_send_transact_cmd_bridges() {
    let tmp = tempdir().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/ipc_transact_cmd");
    let inputs: Vec<_> = ["proxy", "stub"]
        .iter()
        .map(|part| {
            let db = tmp.path().join(format!("{part}.db"));
            analyze_repo(&root.join(part), &db);
            db
        })
        .collect();
    assert!(inputs
        .iter()
        .all(|db| !named_edges(db).iter().any(|(_, _, r)| r == "ipc")));
    let output = tmp.path().join("merged.db");
    let report = merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert_eq!(report.ipc_bridges_added, 7);
    let edges: std::collections::BTreeSet<_> = named_edges(&output)
        .into_iter()
        .filter(|(_, _, r)| r == "ipc")
        .collect();
    let expected = [
        (
            "RenderStateObserverProxy::OnRenderStateChanged",
            "RenderStateObserverService::OnRenderStateChanged",
        ),
        (
            "RenderStateObserverProxy::Notify",
            "RenderStateObserverStub::HandleNotify",
        ),
        (
            "RenderStateObserverProxy::Changed",
            "RenderStateObserverStub::ChangedStub",
        ),
        (
            "RenderStateObserverProxy::DuplicateSends",
            "RenderStateObserverStub::HandleDuplicateSends",
        ),
        (
            "RenderStateObserverProxy::TemplateNotify",
            "RenderStateObserverStub::HandleTemplateNotify",
        ),
        (
            "RenderStateObserverProxy::HelperNotify",
            "RenderStateObserverStub::HandleHelperNotify",
        ),
        (
            "RenderStateObserverClient::Notify",
            "RenderStateObserverStub::HandleNotify",
        ),
    ]
    .into_iter()
    .map(|(from, to)| {
        (
            format!("OHOS::AppExecFwk::{from}"),
            format!("OHOS::AppExecFwk::{to}"),
            "ipc".to_string(),
        )
    })
    .collect();
    assert_eq!(edges, expected);
    let c = Connection::open(&output).unwrap();
    let invalid: i64 = c
        .query_row(
            "SELECT count(*) FROM call_edges WHERE resolution='ipc' AND call_site_id IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(invalid, 0);
}

#[test]
fn separate_repositories_restore_ipc_and_virtual_provider_path() {
    let tmp = tempdir().unwrap();
    let inputs: Vec<_> = ["app", "proxy", "stub"]
        .iter()
        .map(|part| {
            let db = tmp.path().join(format!("{part}.db"));
            analyze_repo(&cross_ipc_fixture(part), &db);
            db
        })
        .collect();
    assert!(inputs
        .iter()
        .all(|db| !named_edges(db).iter().any(|(_, _, r)| r == "ipc")));
    let output = tmp.path().join("all.db");
    let report = merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert!(report.ipc_bridges_added > 0);
    assert!(report.member_calls_added > 0);
    let cli_output = tmp.path().join("cli.db");
    let cli = Command::new(trace_bin())
        .args(&inputs)
        .arg("-o")
        .arg(&cli_output)
        .output()
        .unwrap();
    assert!(cli.status.success());
    assert!(String::from_utf8_lossy(&cli.stderr).contains(&format!(
        "{} IPC bridges and {} member calls reconstructed",
        report.ipc_bridges_added, report.member_calls_added
    )));
    let edges = named_edges(&output);
    assert_eq!(edges, named_edges(&cli_output));
    for (from, to, resolution) in [
        (
            "OHOS::Media::OpenAsset",
            "OHOS::DataShare::DataShareHelperImpl::OpenFile",
            "direct",
        ),
        (
            "OHOS::DataShare::DataShareHelperImpl::OpenFile",
            "OHOS::DataShare::DataShareProxy::OpenFile",
            "direct",
        ),
        (
            "OHOS::DataShare::DataShareProxy::OpenFileInner",
            "OHOS::DataShare::DataShareStub::OpenFileInner",
            "ipc",
        ),
        (
            "OHOS::DataShare::DataShareStub::OpenFileInner",
            "OHOS::DataShare::MediaDataShareStubImpl::OpenFile",
            "direct",
        ),
        (
            "OHOS::DataShare::MediaDataShareStubImpl::OpenFile",
            "OHOS::AbilityRuntime::MediaDataShareExtAbility::OpenFile",
            "direct",
        ),
    ] {
        assert!(
            edges.contains(&(from.into(), to.into(), resolution.into())),
            "missing {from} -> {to}: {edges:?}"
        );
    }
    let c = Connection::open(&output).unwrap();
    let invalid: i64 = c
        .query_row(
            "SELECT count(*) FROM call_edges WHERE resolution='ipc' AND call_site_id IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(invalid, 0);
    let contexts:i64=c.query_row("SELECT count(*) FROM execution_contexts WHERE kind='ipc_handler' AND self_concurrent=1",[],|r|r.get(0)).unwrap();
    assert!(contexts > 0);
    // Mix a legacy JSON input with normalized facts; both merges must recover
    // the same edges, and the staged merge below writes the new layout again.
    let legacy = Connection::open(&inputs[2]).unwrap();
    let facts = trace_db::read_linking_facts(&legacy).unwrap().unwrap();
    legacy
        .execute(
            "UPDATE linking_facts SET version=1,data=?1",
            [serde_json::to_string(&facts).unwrap()],
        )
        .unwrap();
    drop(legacy);
    let mixed = tmp.path().join("mixed.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: mixed.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert_eq!(edges, named_edges(&mixed));
    let stage = tmp.path().join("stage.db");
    merge_databases(
        &inputs[1..],
        &MergeOptions {
            output: stage.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let nested = tmp.path().join("nested.db");
    merge_databases(
        &[inputs[0].clone(), stage],
        &MergeOptions {
            output: nested.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert_eq!(edges, named_edges(&nested));
}

#[test]
fn cross_repo_linking_respects_no_ipc_and_legacy_metadata() {
    let tmp = tempdir().unwrap();
    let proxy = tmp.path().join("proxy.db");
    let status = Command::new(trace_cli_bin())
        .arg("analyze")
        .arg(cross_ipc_fixture("proxy"))
        .arg("--no-ipc")
        .arg("-o")
        .arg(&proxy)
        .status()
        .unwrap();
    assert!(status.success());
    let stub = tmp.path().join("stub.db");
    analyze_repo(&cross_ipc_fixture("stub"), &stub);
    let output = tmp.path().join("merged.db");
    merge_databases(
        &[proxy.clone(), stub.clone()],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert!(named_edges(&output).iter().all(|(_, _, r)| r != "ipc"));
    Connection::open(&proxy)
        .unwrap()
        .execute_batch("DROP TABLE linking_facts")
        .unwrap();
    let report = merge_databases(
        &[proxy.clone(), stub.clone()],
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    assert!(report
        .warnings
        .iter()
        .any(|w| w.kind == WarningKind::MissingLinkingFacts));
    Connection::open(&stub)
        .unwrap()
        .execute("UPDATE linking_facts SET version=99", [])
        .unwrap();
    let before = fs::read(&output).unwrap();
    assert!(merge_databases(
        &[proxy, stub],
        &MergeOptions {
            output: output.clone(),
            verbose: false
        }
    )
    .is_err());
    assert_eq!(before, fs::read(output).unwrap());
}

#[test]
fn cross_repo_members_keep_overload_nonvirtual_and_final_rules() {
    let tmp = tempdir().unwrap();
    let mut inputs = vec![];
    for (name, source) in [
        (
            "base",
            r#"namespace api {
            class Base {public: virtual int Run(int x); int Fixed(int x);};
            class Final final:public Base {public:int Run(int x) override {return x;}};
            int invoke(Base *p){return p->Run(1);}
            int fixed(Base *p){return p->Fixed(1);}
            int final_call(Final *p){return p->Run(1);}
        }
        namespace a {int unresolved(Unknown *p){return p->Run(1);}}
        "#,
        ),
        (
            "derived",
            r#"namespace api {
            class Derived:public Base {public:
                int Run(int x){return x;}
                int Run(double x){return 0;}
                int Fixed(int x){return x;}
            };
            class BeyondFinal:public Final {public:int Run(int x){return x;}};
        }
        namespace a {class Unknown {public:int Run(int x){return x;}};}
        namespace b {class Unknown {public:int Run(int x){return x;}};}
        "#,
        ),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let out = tmp.path().join("out.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let c = Connection::open(&out).unwrap();
    let methods:Vec<String>=c.prepare("SELECT f.signature FROM call_edges e JOIN functions a ON a.id=e.caller_fn_id JOIN functions f ON f.id=e.callee_fn_id WHERE a.name='api::invoke' AND f.name='api::Derived::Run'").unwrap().query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(methods.len(), 1, "{methods:?}");
    assert!(methods[0].contains("int"));
    let edges = named_edges(&out);
    assert!(!edges
        .iter()
        .any(|(a, b, _)| a == "api::fixed" && b == "api::Derived::Fixed"));
    assert!(!edges
        .iter()
        .any(|(a, b, _)| a == "api::final_call" && b == "api::BeyondFinal::Run"));
    for target in ["a::Unknown::Run", "b::Unknown::Run"] {
        assert!(
            edges
                .iter()
                .any(|(a, b, _)| a == "a::unresolved" && b == target),
            "a declaration in another input must not make a guessed namespace certain"
        );
    }
}

#[test]
fn cross_repo_ipc_crosses_images_but_member_recovery_requires_link_visibility() {
    let tmp = tempdir().unwrap();
    let mut inputs = vec![];
    for (part, file) in [
        ("app", "media.cpp"),
        ("proxy", "client.cpp"),
        ("stub", "server.cpp"),
    ] {
        let repo = tmp.path().join(part);
        fs::create_dir(&repo).unwrap();
        fs::copy(cross_ipc_fixture(part).join(file), repo.join(file)).unwrap();
        fs::write(repo.join("compile_commands.json"),serde_json::json!([
            {"directory":repo,"file":file,"output":"code.o","arguments":["c++","-c",file,"-o","code.o"]}
        ]).to_string()).unwrap();
        fs::write(
            repo.join("link_commands.json"),
            serde_json::json!([
                {"directory":repo,"output":part,"arguments":["c++","code.o","-o",part]}
            ])
            .to_string(),
        )
        .unwrap();
        let db = tmp.path().join(format!("{part}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let output = tmp.path().join("all.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let c = Connection::open(&output).unwrap();
    let ipc:i64=c.query_row("SELECT count(*) FROM call_edges e JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id WHERE e.resolution='ipc' AND a.target_id!=b.target_id",[],|r|r.get(0)).unwrap();
    assert!(ipc > 0);
    let edges = named_edges(&output);
    assert!(!edges.iter().any(|(a, b, _)| a == "OHOS::Media::OpenAsset"
        && b == "OHOS::DataShare::DataShareHelperImpl::OpenFile"));
}

#[test]
fn different_snapshots_at_one_root_recover_members_across_merge_stages() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("same");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("base.h"),
        "class Base { public: virtual int Run(int); };\n",
    )
    .unwrap();
    let one = tmp.path().join("one.db");
    fs::write(
        repo.join("main.cpp"),
        "#include \"base.h\"\nint invoke(Base *p) { return p->Run(1); }\n",
    )
    .unwrap();
    analyze_repo(&repo, &one);
    let two = tmp.path().join("two.db");
    fs::write(
        repo.join("main.cpp"),
        "#include \"base.h\"\nclass Derived : public Base { public: int Run(int x) override { return x; } };\n",
    )
    .unwrap();
    analyze_repo(&repo, &two);
    let a = Connection::open(&one).unwrap();
    let b = Connection::open(&two).unwrap();
    let root = |c: &Connection| -> String {
        c.query_row("SELECT target_root FROM analysis_run", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(root(&a), root(&b));
    assert_ne!(
        trace_db::database_identity(&a).unwrap(),
        trace_db::database_identity(&b).unwrap()
    );
    let flat = tmp.path().join("flat.db");
    assert!(merge_into(&[one.clone(), two.clone()], &flat).member_calls_added > 0);
    let expected = named_edges(&flat);
    assert!(expected.contains(&("invoke".into(), "Derived::Run".into(), "direct".into())));
    assert!(expected.contains(&("invoke".into(), "Base::Run".into(), "external".into())));
    let stage = tmp.path().join("stage.db");
    merge_into(std::slice::from_ref(&one), &stage);
    let recovered_id = |db: &std::path::Path| -> i64 {
        Connection::open(db).unwrap().query_row(
            "SELECT e.id FROM call_edges e JOIN functions a ON a.id=e.caller_fn_id
             JOIN functions b ON b.id=e.callee_fn_id WHERE a.name='invoke' AND b.name='Derived::Run'",
            [], |r| r.get(0)).unwrap()
    };
    let flat_conn = Connection::open(&flat).unwrap();
    let flat_facts = trace_db::read_linking_facts(&flat_conn).unwrap().unwrap();
    let origin = &flat_facts
        .calls
        .iter()
        .find(|c| c.name == "Base::Run")
        .unwrap()
        .origin;
    assert!(origin.starts_with("analysis:"));
    assert!(!flat_facts
        .functions
        .iter()
        .find(|f| f.name == "Derived::Run")
        .unwrap()
        .definition_origins
        .contains(origin));
    for (name, inputs) in [
        ("reverse", vec![two.clone(), one.clone()]),
        ("staged", vec![stage, two]),
        ("overlap", vec![flat.clone(), one.clone()]),
        ("reverse-overlap", vec![one, flat.clone()]),
    ] {
        let output = tmp.path().join(format!("{name}.db"));
        merge_into(&inputs, &output);
        assert_eq!(expected, named_edges(&output), "{name}");
        assert_eq!(recovered_id(&flat), recovered_id(&output), "{name}");
        let c = Connection::open(output).unwrap();
        let facts = trace_db::read_linking_facts(&c).unwrap().unwrap();
        assert_eq!(flat_facts.calls.len(), facts.calls.len(), "{name}");
        assert_eq!(
            origin,
            &facts
                .calls
                .iter()
                .find(|c| c.name == "Base::Run")
                .unwrap()
                .origin,
            "{name}"
        );
    }
}

#[test]
fn single_input_merge_recovers_implicit_inherited_members() {
    let tmp = tempdir().unwrap();
    let input = tmp.path().join("input.db");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/cpp_template_base_fallback");
    analyze_repo(&fixture, &input);
    let recovered = (
        "LateHandler::HandlePerform".into(),
        "LateHandlerService::Perform".into(),
        "direct".into(),
    );
    assert!(!named_edges(&input).contains(&recovered));
    let output = tmp.path().join("output.db");
    assert!(merge_into(&[input], &output).member_calls_added > 0);
    assert!(named_edges(&output).contains(&recovered));
}

#[test]
fn stored_alias_facts_are_canonical_and_do_not_accumulate_on_overlap() {
    let tmp = tempdir().unwrap();
    let inputs: Vec<_> = ["A", "B"]
        .into_iter()
        .map(|name| {
            let repo = tmp.path().join(name);
            fs::create_dir(&repo).unwrap();
            fs::write(
                repo.join("main.cpp"),
                format!("class {name} {{}}; using Handle = {name};\n"),
            )
            .unwrap();
            let db = tmp.path().join(format!("{name}.db"));
            analyze_repo(&repo, &db);
            db
        })
        .collect();
    let flat = tmp.path().join("flat.db");
    merge_into(&inputs, &flat);
    let aliases = |db: &std::path::Path| {
        let c = Connection::open(db).unwrap();
        trace_db::read_linking_facts(&c).unwrap().unwrap().aliases
    };
    let expected = aliases(&flat);
    assert_eq!(
        expected.iter().filter(|(name, _)| name == "Handle").count(),
        2
    );
    let reversed = tmp.path().join("reversed.db");
    merge_into(&[inputs[1].clone(), inputs[0].clone()], &reversed);
    assert_eq!(expected, aliases(&reversed));
    let overlap = tmp.path().join("overlap.db");
    merge_into(&[flat, inputs[0].clone()], &overlap);
    assert_eq!(expected, aliases(&overlap));
}

#[test]
fn scoped_caller_recovers_targetless_virtuals_without_dispatching_nonvirtual_overloads() {
    let tmp = tempdir().unwrap();
    let include = tmp.path().join("include");
    let caller = tmp.path().join("caller");
    let provider = tmp.path().join("provider");
    for dir in [&include, &caller, &provider] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        include.join("base.h"),
        "class Base { public: virtual int Run(int) = 0; int Run(double); };\n",
    )
    .unwrap();
    fs::write(caller.join("main.cpp"), "#include \"base.h\"\nint use_double(Base *p) { return p->Run(3.14); } int use_int(Base *p) { return p->Run(1); }\n").unwrap();
    fs::write(provider.join("main.cpp"), "#include \"base.h\"\nclass Derived : public Base { public: int Run(int x) override { return x; } int Run(double x) { return 2; } };\n").unwrap();
    let a = tmp.path().join("caller.db");
    let b = tmp.path().join("provider.db");
    analyze_executable(&caller, &include, &a, false);
    analyze_repo_with(
        &provider,
        &b,
        &[std::ffi::OsStr::new("--include"), include.as_os_str()],
    );
    let input = Connection::open(&a).unwrap();
    assert!(input
        .query_row(
            "SELECT target_id IS NOT NULL FROM functions WHERE name='use_int'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    let input = Connection::open(&b).unwrap();
    assert_eq!(input.query_row("SELECT count(*) FROM functions WHERE name='Derived::Run' AND is_defined=1 AND target_id IS NULL", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    let output = tmp.path().join("output.db");
    merge_into(&[a, b], &output);
    let edges = named_edges(&output);
    assert!(edges.contains(&("use_int".into(), "Derived::Run".into(), "direct".into())));
    assert!(!edges
        .iter()
        .any(|(from, to, _)| from == "use_double" && to == "Derived::Run"));
}

#[test]
fn provider_final_boundaries_are_image_specific_in_flat_and_staged_merges() {
    for final_class in [false, true] {
        let tmp = tempdir().unwrap();
        let include = tmp.path().join("include");
        fs::create_dir(&include).unwrap();
        fs::write(
            include.join("base.h"),
            "class Base { public: virtual int Run(int) = 0; };\n",
        )
        .unwrap();
        let mut dbs = Vec::new();
        for (name, source) in [
            ("caller", "#include \"base.h\"\nint invoke(Base *p) { return p->Run(1); }".to_owned()),
            ("final", format!("#include \"base.h\"\nclass Derived {} : public Base {{ public: int Run(int x) {} {{ return x; }} }};", if final_class {"final"} else {""}, if final_class {"override"} else {"final"})),
            ("open", "#include \"base.h\"\nclass Derived : public Base { public: int Run(int x) override { return x; } }; class Leaf : public Derived { public: int Run(int x) override { return x+1; } };".into()),
        ] {
            let repo = tmp.path().join(name);
            fs::create_dir(&repo).unwrap();
            fs::write(repo.join("main.cpp"), source).unwrap();
            let db = tmp.path().join(format!("{name}.db"));
            if name == "caller" {
                analyze_repo_with(&repo, &db, &[std::ffi::OsStr::new("--include"), include.as_os_str()]);
            } else {
                analyze_executable(&repo, &include, &db, false);
            }
            dbs.push(db);
        }
        let flat = tmp.path().join("flat.db");
        merge_into(&dbs, &flat);
        let expected = named_edges(&flat);
        assert!(
            expected
                .iter()
                .any(|(a, b, _)| a == "invoke" && b == "Leaf::Run"),
            "class final={final_class}: {expected:?}"
        );
        let edge_ids = |db: &std::path::Path| {
            let c = Connection::open(db).unwrap();
            let ids = c
                .prepare("SELECT id FROM call_edges ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            ids
        };
        for (first, last) in [(2, 1), (1, 2)] {
            let stage = tmp.path().join(format!("stage-{first}.db"));
            merge_into(&[dbs[0].clone(), dbs[first].clone()], &stage);
            let output = tmp.path().join(format!("staged-{first}.db"));
            merge_into(&[stage, dbs[last].clone()], &output);
            assert_eq!(expected, named_edges(&output));
            assert_eq!(edge_ids(&flat), edge_ids(&output));
        }
        let reverse = tmp.path().join("reverse.db");
        merge_into(&[dbs[2].clone(), dbs[1].clone(), dbs[0].clone()], &reverse);
        assert_eq!(expected, named_edges(&reverse));
        assert_eq!(edge_ids(&flat), edge_ids(&reverse));
    }
}

#[test]
fn unresolved_parameter_typedef_remains_uncertain_after_fact_roundtrip() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        ("caller", "class Base { public: virtual int Run(MySize) = 0; }; int invoke(Base *p) { return p->Run(1); }"),
        ("provider", "using MySize = unsigned long; class Base { public: virtual int Run(MySize) = 0; }; class Derived : public Base { public: int Run(MySize x) override { return x; } };"),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("main.cpp"),source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo,&db);
        inputs.push(db);
    }
    let c = Connection::open(&inputs[0]).unwrap();
    let facts = trace_db::read_linking_facts(&c).unwrap().unwrap();
    assert!(facts
        .functions
        .iter()
        .any(|f| f.guessed_params.iter().any(|n| n.ends_with("MySize"))));
    let flat = tmp.path().join("flat.db");
    merge_into(&inputs, &flat);
    assert!(named_edges(&flat)
        .iter()
        .any(|(a, b, _)| a == "invoke" && b == "Derived::Run"));
    let stage = tmp.path().join("stage.db");
    merge_into(&inputs[..1], &stage);
    let staged = tmp.path().join("staged.db");
    merge_into(&[stage, inputs[1].clone()], &staged);
    assert_eq!(named_edges(&flat), named_edges(&staged));
}

#[test]
fn reconstructed_members_obey_weak_strength_for_each_overload() {
    for virtual_call in [false, true] {
        let tmp = tempdir().unwrap();
        let include = tmp.path().join("include");
        fs::create_dir(&include).unwrap();
        fs::write(include.join("api.h"), if virtual_call {
            "class Base { public: virtual int Run(int) = 0; }; class Api : public Base { public: int Run(int) override; };"
        } else { "class Api { public: int Run(int); };" }).unwrap();
        let mut inputs = Vec::new();
        for (name, source) in [
            (
                "caller",
                format!(
                    "#include \"api.h\"\nint invoke({} *p) {{ return p->Run(1); }}",
                    if virtual_call { "Base" } else { "Api" }
                ),
            ),
            (
                "weak",
                "#include \"api.h\"\n__attribute__((weak)) int Api::Run(int x) { return x; }"
                    .into(),
            ),
            (
                "strong",
                "#include \"api.h\"\nint Api::Run(int x) { return x+1; }".into(),
            ),
        ] {
            let repo = tmp.path().join(name);
            fs::create_dir(&repo).unwrap();
            fs::write(repo.join("main.cpp"), source).unwrap();
            let db = tmp.path().join(format!("{name}.db"));
            analyze_repo_with(
                &repo,
                &db,
                &[std::ffi::OsStr::new("--include"), include.as_os_str()],
            );
            inputs.push(db);
        }
        let out = tmp.path().join("out.db");
        merge_into(&inputs, &out);
        let c = Connection::open(out).unwrap();
        let callees:Vec<String>=c.prepare("SELECT file.path FROM call_edges e JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id JOIN files file ON file.id=b.file_id WHERE a.name='invoke' AND b.is_defined=1").unwrap()
            .query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
        assert!(!callees.is_empty(), "virtual={virtual_call}");
        assert!(
            callees
                .iter()
                .all(|path| std::path::Path::new(path).ends_with("strong/main.cpp")),
            "virtual={virtual_call}: {callees:?}"
        );
    }
}

#[test]
fn defined_nonvirtual_member_binding_stays_in_its_translation_unit() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    for name in ["caller", "foreign"] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        let source = format!(
            "class Api {{ public: int Run(int); }}; int Api::Run(int x) {{return x;}} {}",
            if name == "caller" {
                "int invoke(Api *p) {return p->Run(1);}"
            } else {
                ""
            }
        );
        fs::write(repo.join("main.cpp"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let out = tmp.path().join("out.db");
    merge_into(&inputs, &out);
    let c = Connection::open(out).unwrap();
    let targets:Vec<String>=c.prepare("SELECT file.path FROM call_edges e JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id JOIN files file ON file.id=b.file_id WHERE a.name='invoke'").unwrap().query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(targets.len(), 1);
    assert!(std::path::Path::new(&targets[0]).ends_with("caller/main.cpp"));
}

#[test]
fn merged_const_overloads_on_same_source_line_remain_distinct() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let source = "void MutableBody() {} void ConstBody() {}\nstruct C { void f() { MutableBody(); } void f() const { ConstBody(); } };\n";
    fs::write(repo.join("main.cpp"), source).unwrap();
    let db = tmp.path().join("in.db");
    analyze_repo(&repo, &db);
    let out = tmp.path().join("out.db");
    merge_into(&[db], &out);
    let c = Connection::open(out).unwrap();
    let fns: Vec<(String, String)> = c
        .prepare("SELECT name, signature FROM functions WHERE name = 'C::f' ORDER BY signature")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        fns.len(),
        2,
        "two distinct C::f overloads in merged database: {fns:?}"
    );
    assert_eq!(fns[0].1, "C::f()");
    assert_eq!(fns[1].1, "C::f() const");
}

#[test]
fn merged_member_template_overloads_on_same_source_line_remain_distinct() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let source = "void TBody() {} void NBody() {}\nstruct A { template<class U=void> void f(){TBody();} void f(){NBody();} };\n";
    fs::write(repo.join("main.cpp"), source).unwrap();
    let db = tmp.path().join("in.db");
    analyze_repo(&repo, &db);
    let out = tmp.path().join("out.db");
    merge_into(&[db], &out);
    let c = Connection::open(out).unwrap();
    let fns: Vec<(String, String)> = c
        .prepare("SELECT name, signature FROM functions WHERE name = 'A::f' ORDER BY signature")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        fns.len(),
        2,
        "two distinct A::f overloads in merged database: {fns:?}"
    );
    assert_eq!(fns[0].1, "A::f()");
    assert_eq!(fns[1].1, "A::f() <template>");
}

#[test]
fn separate_databases_preserve_selected_reference_overloads() {
    let tmp = tempfile::tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            r#"
struct T {};
void take(T&);
void take(T&&);
void run(T& t) { take(std::move(t)); }
void pointer(T*&&);
void run_pointer(T* t) { pointer(std::move(t)); }
void qualified_pointer(const T*&&);
void run_qualified(const T* t) { qualified_pointer(std::move(t)); }
"#,
        ),
        (
            "provider",
            r#"
struct T {};
void take(T&) {}
void take(T&&) {}
void pointer(T*) {}
void pointer(T*&&) {}
void qualified_pointer(T*&&) {}
void qualified_pointer(const T*&&) {}
"#,
        ),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let out = tmp.path().join("out.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(&out).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT caller.name, callee.line_start, e.resolution
         FROM call_edges e
         JOIN functions caller ON caller.id = e.caller_fn_id
         JOIN functions callee ON callee.id = e.callee_fn_id
         WHERE callee.is_defined = 1 AND
               ((caller.name = 'run' AND callee.name = 'take') OR
                (caller.name = 'run_pointer' AND callee.name = 'pointer') OR
                (caller.name = 'run_qualified' AND callee.name = 'qualified_pointer'))
         ORDER BY caller.name, callee.line_start",
        )
        .unwrap();
    let targets: Vec<(String, i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        targets,
        [
            ("run".into(), 4, "direct".into()),
            ("run_pointer".into(), 6, "direct".into()),
            ("run_qualified".into(), 8, "direct".into()),
        ]
    );
}

#[test]
fn nominal_class_specializations_keep_overloads_distinct_across_databases() {
    let common = "template<class T> struct A {};
        using IntA = A<int>;
        template<> struct A<int> { static int& ref; };
        template<> struct A<long> { static int& ref; };";
    for explicit_input in ["caller", "provider"] {
        let tmp = tempdir().unwrap();
        let inputs: Vec<_> = [
            (
                "caller",
                "void use(IntA*); void use(A<long>*);
            void run(IntA* p) { ::use(p); }",
            ),
            ("provider", "void use(A<long>*) {} void use(A<int>*) {}"),
        ]
        .into_iter()
        .map(|(name, tail)| {
            let repo = tmp.path().join(name);
            fs::create_dir(&repo).unwrap();
            let types = if name == explicit_input {
                common
            } else {
                "template<class T> struct A {}; using IntA = A<int>;"
            };
            fs::write(repo.join("code.cpp"), format!("{types}\n{tail}")).unwrap();
            let db = tmp.path().join(format!("{name}.db"));
            analyze_repo(&repo, &db);
            let conn = Connection::open(&db).unwrap();
            let signatures: Vec<String> = conn
                .prepare("SELECT signature FROM functions WHERE name = 'use' ORDER BY signature")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                signatures,
                ["use(A<int>*) [refs=value]", "use(A<long>*) [refs=value]"],
                "{name}"
            );
            db
        })
        .collect();
        let output = tmp.path().join("merged.db");
        merge_into(&inputs, &output);
        let conn = Connection::open(output).unwrap();
        let targets: Vec<(String, bool, String)> = conn
        .prepare("SELECT b.signature, b.is_defined, e.resolution FROM call_edges e
                  JOIN functions a ON a.id = e.caller_fn_id JOIN functions b ON b.id = e.callee_fn_id
                  WHERE a.name = 'run' AND b.name = 'use'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
        assert_eq!(
            targets,
            [("use(A<int>*) [refs=value]".into(), true, "direct".into())]
        );
    }
}

#[test]
fn legacy_missing_reference_forms_do_not_prove_a_weak_override() {
    let dir = tempdir().unwrap();
    let cases = [
        ("caller", "int take(...); int run() { return take(1); }"),
        (
            "legacy",
            "struct Q {}; __attribute__((weak)) int take(Q*) { return 1; }",
        ),
        ("current", "struct Q {}; int take(Q*&) { return 2; }"),
    ];
    let inputs: Vec<_> = cases
        .into_iter()
        .map(|(name, source)| {
            let repo = dir.path().join(name);
            fs::create_dir(&repo).unwrap();
            fs::write(repo.join("main.cpp"), source).unwrap();
            let db = dir.path().join(format!("{name}.db"));
            analyze_repo(&repo, &db);
            if name == "legacy" {
                let conn = Connection::open(&db).unwrap();
                assert_eq!(conn.execute(
                "UPDATE functions SET signature = 'take(Q*)' WHERE name = 'take' AND is_weak = 1",
                [],
            ).unwrap(), 1);
                trace_db::record_database_identity(&conn).unwrap();
            }
            db
        })
        .collect();
    let output = dir.path().join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(output).unwrap();
    let targets: Vec<(bool, String)> = conn
        .prepare(
            "SELECT b.is_weak, e.resolution FROM call_edges e
         JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id
         WHERE a.name='run' AND b.name='take' AND b.is_defined=1 ORDER BY b.is_weak",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        targets,
        [(false, "ambiguous".into()), (true, "ambiguous".into())]
    );
}

#[test]
fn member_reference_signatures_use_explicit_parameter_slots() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            r#"
struct T {};
struct C { virtual void f(T*&, T*) = 0; };
void run(C& c, T*& a, T* b) { c.f(a, b); }
"#,
        ),
        (
            "provider",
            r#"
struct T {};
struct C {
    virtual void f(T*&, T*) {}
    virtual void f(T*&, T*&) {}
};
"#,
        ),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), source).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    let caller = Connection::open(&inputs[0]).unwrap();
    let signature: String = caller
        .query_row(
            "SELECT signature FROM functions WHERE name = 'C::f'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(signature, "C::f(T*, T*) [refs=&:m,value]");

    let out = tmp.path().join("out.db");
    merge_into(&inputs, &out);
    let conn = Connection::open(out).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT callee.signature FROM call_edges e
             JOIN functions caller ON caller.id = e.caller_fn_id
             JOIN functions callee ON callee.id = e.callee_fn_id
             WHERE caller.name = 'run' AND callee.name = 'C::f' AND callee.is_defined = 1",
        )
        .unwrap();
    let targets: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(targets, [signature]);
}

#[test]
fn separate_databases_relink_selected_allocator_specializations() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    let common =
        "namespace app { template<auto N> int* malloc(int); template<class T> T* calloc(int); }\n";
    for (name, source) in [
        (
            "caller",
            r#"
namespace app { template<> int* malloc<1>(int); template<> int* malloc<3>(int); }
void run() { app::malloc<1>(0); }
void missing() { app::malloc<3>(0); }
namespace app { template<> int* calloc(int); }
void deduced() { app::calloc<int>(0); }
namespace app {
template<class T, class U> int* realloc(T, U);
template<> int* realloc<int>(int, long*);
}
void partially_written() { app::realloc<int, long*>(0, nullptr); }
namespace app {
template<class T, class U> int* calloc(T, const U&);
template<> int* calloc<int>(int, const long&);
}
void reference_argument(const long& value) { app::calloc<int, long>(0, value); }
namespace rvalue {
template<class T, class U> int* realloc(T, U&&);
template<> int* realloc<int>(int, long&&);
}
void rvalue_argument() { rvalue::realloc<int, long>(0, 1L); }
"#,
        ),
        (
            "provider",
            r#"
namespace app {
int* malloc(int) { return nullptr; }
template<auto N> int* malloc(int) { return nullptr; }
template<> int* malloc<1u>(int) { return nullptr; }
template<> int* malloc<2>(int) { return nullptr; }
template<> int* malloc<1>(int) { return nullptr; }
template<> int* calloc<int>(int) { return nullptr; }
template<class T, class U> int* realloc(T, U);
template<> int* realloc<int, short>(int, short) { return nullptr; }
template<> int* realloc<int, long*>(int, long*) { return nullptr; }
template<class T, class U> int* calloc(T, const U&);
template<> int* calloc<int, long>(int, const long&) { return nullptr; }
}
namespace rvalue {
template<class T, class U> int* realloc(T, U&&);
template<> int* realloc<int, long>(int, long&&) { return nullptr; }
}
"#,
        ),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), format!("{common}{source}")).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    // The completed identity is the same string in both databases, so the
    // relink below can compare it as part of the callee signature.
    let identity = "app::realloc(int, long*) <specialized-fixed<int,long*>> [refs=-,value]";
    for db in &inputs {
        let conn = Connection::open(db).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM functions WHERE name = 'app::realloc' AND signature = ?1",
                [identity],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "{identity} in {}", db.display());
    }
    let out = tmp.path().join("out.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(&out).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT caller.name, callee.signature, callee.line_start FROM call_edges e
         JOIN functions caller ON caller.id = e.caller_fn_id
         JOIN functions callee ON callee.id = e.callee_fn_id
         WHERE caller.name IN ('run', 'missing', 'deduced', 'partially_written', 'reference_argument', 'rvalue_argument')
           AND callee.name IN ('app::malloc', 'app::calloc', 'app::realloc', 'rvalue::realloc') AND callee.is_defined = 1
         ORDER BY caller.name, callee.line_start",
        )
        .unwrap();
    let targets: Vec<(String, String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        targets,
        [
            (
                "deduced".into(),
                "app::calloc(int) <specialized-fixed<int>>".into(),
                9
            ),
            (
                "partially_written".into(),
                "app::realloc(int, long*) <specialized-fixed<int,long*>> [refs=-,value]".into(),
                12
            ),
            (
                "reference_argument".into(),
                "app::calloc(int, long*) <specialized-fixed<int,long>> [refs=-,const&]".into(),
                14
            ),
            (
                "run".into(),
                "app::malloc(int) <specialized-fixed<1:Int>>".into(),
                8
            ),
            (
                "rvalue_argument".into(),
                "rvalue::realloc(int, long*) <specialized-fixed<int,long>> [refs=-,&&]".into(),
                18
            ),
        ]
    );
}

#[test]
fn separate_databases_relink_allocator_primary_templates() {
    let tmp = tempdir().unwrap();
    let mut inputs = Vec::new();
    let common = "namespace app { template<class T> int* malloc(int); }\n";
    for (name, source) in [
        (
            "caller",
            r#"
void run() { app::malloc<char>(0); }
"#,
        ),
        (
            "provider",
            r#"
namespace app {
int* malloc(int) { return nullptr; }
template<class T> int* malloc(int) { return nullptr; }
}
"#,
        ),
    ] {
        let repo = tmp.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("code.cpp"), format!("{common}{source}")).unwrap();
        let db = tmp.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        inputs.push(db);
    }
    // The primary template carries the same identity marker in both
    // databases; the ordinary overload carries a distinct marker.
    for db in &inputs {
        let conn = Connection::open(db).unwrap();
        let signature: String = conn
            .query_row(
                "SELECT signature FROM functions
                 WHERE name = 'app::malloc' AND signature LIKE '% <template>'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(signature, "app::malloc(int) <template>");
    }
    let out = tmp.path().join("out.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(out).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT callee.signature, callee.line_start FROM call_edges e
         JOIN functions caller ON caller.id = e.caller_fn_id
         JOIN functions callee ON callee.id = e.callee_fn_id
         WHERE caller.name = 'run' AND callee.name = 'app::malloc' AND callee.is_defined = 1",
        )
        .unwrap();
    let targets: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        targets,
        [("app::malloc(int) <template>".into(), 5)],
        "the call must relink to the template definition, not the ordinary overload"
    );
}

#[test]
fn legacy_unmarked_allocator_keeps_template_and_strong_ordinary_candidates() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        ("legacy", "namespace app { template<class T> void* malloc(int); }\nvoid legacy() { app::malloc<char>(0); }"),
        ("ordinary", "namespace app { void* malloc(int); }\nvoid ordinary() { app::malloc(0); }"),
        ("provider", "namespace app { template<class T> void* malloc(int) { return nullptr; } }"),
        ("weak", "namespace app { __attribute__((weak)) void* malloc(int) { return nullptr; } }"),
        ("strong", "namespace app { void* malloc(int) { return nullptr; } }"),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("input.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        if name == "legacy" {
            let conn = Connection::open(&db).unwrap();
            // The schema is supported, but this signature predates template identity.
            assert_eq!(conn.execute(
                "UPDATE functions SET signature = 'app::malloc(int)'
                 WHERE signature = 'app::malloc(int) <template>'",
                [],
            ).unwrap(), 1);
        }
        inputs.push(db);
    }
    let out = dir.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(out).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT a.name, b.signature, b.is_defined, b.is_weak FROM call_edges e
         JOIN functions a ON a.id = e.caller_fn_id
         JOIN functions b ON b.id = e.callee_fn_id
         WHERE b.name = 'app::malloc' ORDER BY a.name, b.signature",
        )
        .unwrap();
    let targets: Vec<(String, String, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        targets,
        [
            ("legacy".into(), "app::malloc(int) <ordinary>".into(), 1, 0),
            ("legacy".into(), "app::malloc(int) <template>".into(), 1, 0),
            (
                "ordinary".into(),
                "app::malloc(int) <ordinary>".into(),
                1,
                0
            ),
        ]
    );
}

#[test]
fn relink_allocator_specialization_with_an_unresolved_argument() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            r#"
namespace app {
template<int N> int* malloc(int);
template<> int* malloc<1 + 1>(int);
}
void unresolved() { app::malloc<1 + 1>(0); }
"#,
        ),
        (
            "different",
            r#"
namespace app {
template<int N> int* malloc(int);
template<> int* malloc<3>(int);
}
void different() { app::malloc<3>(0); }
"#,
        ),
        (
            "provider",
            r#"
namespace app {
template<int N> int* malloc(int);
template<> int* malloc<2>(int) { return nullptr; }
}
"#,
        ),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("input.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        inputs.push(db);
    }
    let out = dir.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(out).unwrap();
    for (caller, identity) in [
        (
            "unresolved",
            Some("app::malloc(int) <specialized-fixed<2>>"),
        ),
        ("different", None),
    ] {
        let mut stmt = conn
            .prepare(
                "SELECT b.signature FROM call_edges e
                 JOIN functions a ON a.id = e.caller_fn_id
                 JOIN functions b ON b.id = e.callee_fn_id
                 WHERE a.name = ?1 AND b.name = 'app::malloc' AND b.is_defined = 1",
            )
            .unwrap();
        let targets: Vec<String> = stmt
            .query_map([caller], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            targets,
            identity.into_iter().collect::<Vec<_>>(),
            "{caller}"
        );
    }
}

#[test]
fn mixed_allocator_signature_versions_prefer_strong_ordinary_definitions() {
    for legacy_input in ["caller", "provider"] {
        let dir = tempdir().unwrap();
        let mut inputs = Vec::new();
        for (name, source) in [
            ("caller", "namespace app { __attribute__((weak)) int* malloc(int) { return nullptr; } }\nvoid run() { app::malloc(0); }"),
            ("provider", "namespace app { int* malloc(int) { return nullptr; } }"),
        ] {
            let root = dir.path().join(name);
            fs::create_dir(&root).unwrap();
            fs::write(root.join("input.cpp"), source).unwrap();
            let db = dir.path().join(format!("{name}.db"));
            analyze_repo(&root, &db);
            if name == legacy_input {
                let conn = Connection::open(&db).unwrap();
                assert_eq!(
                    conn.execute(
                        "UPDATE functions SET signature = 'app::malloc(int)'
                         WHERE signature = 'app::malloc(int) <ordinary>'",
                        [],
                    )
                    .unwrap(),
                    1
                );
            }
            inputs.push(db);
        }
        let out = dir.path().join("merged.db");
        merge_databases(
            &inputs,
            &MergeOptions {
                output: out.clone(),
                verbose: false,
            },
        )
        .unwrap();
        let conn = Connection::open(out).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT b.is_weak FROM call_edges e
                 JOIN functions a ON a.id = e.caller_fn_id
                 JOIN functions b ON b.id = e.callee_fn_id
                 WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1",
            )
            .unwrap();
        let strengths: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(strengths, [0], "legacy {legacy_input}");
    }
}

#[test]
fn unresolved_allocator_arguments_keep_distinct_weak_specializations() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, specialization, caller) in [
        (
            "caller",
            "template<> int* malloc<1 + 1>(int);",
            "void run() { app::malloc<1 + 1>(0); }",
        ),
        (
            "weak",
            "template<> __attribute__((weak)) int* malloc<2>(int) { return nullptr; }",
            "",
        ),
        (
            "strong",
            "template<> int* malloc<3>(int) { return nullptr; }",
            "",
        ),
        (
            "strong_override",
            "template<> int* malloc<2>(int) { return nullptr; }",
            "",
        ),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("input.cpp"),
            format!(
                "namespace app {{ template<int N> int* malloc(int); {specialization} }}\n{caller}"
            ),
        )
        .unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        inputs.push(db);
    }

    for (count, weak) in [(3, 1), (4, 0)] {
        let out = dir.path().join(format!("merged-{count}.db"));
        merge_databases(
            &inputs[..count],
            &MergeOptions {
                output: out.clone(),
                verbose: false,
            },
        )
        .unwrap();
        let conn = Connection::open(out).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT b.signature, b.is_weak FROM call_edges e
                 JOIN functions a ON a.id = e.caller_fn_id
                 JOIN functions b ON b.id = e.callee_fn_id
                 WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1
                 ORDER BY b.signature, b.is_weak",
            )
            .unwrap();
        let targets: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            targets,
            [
                ("app::malloc(int) <specialized-fixed<2>>".into(), weak),
                ("app::malloc(int) <specialized-fixed<3>>".into(), 0),
            ]
        );
    }
}

#[test]
fn mixed_allocator_signature_versions_relink_padded_specializations() {
    check_mixed_padded_specializations(false);
}

#[test]
fn mixed_padded_allocator_signatures_prefer_strong_definitions() {
    check_mixed_padded_specializations(true);
}

fn check_mixed_padded_specializations(weak_caller: bool) {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, attribute, body, caller) in [
        (
            "caller",
            if weak_caller {
                "__attribute__((weak))"
            } else {
                ""
            },
            if weak_caller {
                " { return nullptr; }"
            } else {
                ";"
            },
            "void run(long* arg) { app::malloc<int>(7, arg); }",
        ),
        ("provider", "", " { return nullptr; }", ""),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("input.cpp"),
            format!(
                "namespace app {{
                    template<class T, class U> int* malloc(T, U*);
                    template<> {attribute} int* malloc<int>(int, long*){body}
                }}
                {caller}"
            ),
        )
        .unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        inputs.push(db);
    }

    let current = "<specialized-fixed<int,~>>";
    let legacy_signatures = ["<specialized<int>>", "<specialized<int,?>>"];
    for (case, (legacy_input, legacy)) in [0, 1]
        .into_iter()
        .flat_map(|input| legacy_signatures.map(|signature| (input, signature)))
        .enumerate()
    {
        let conn = Connection::open(&inputs[legacy_input]).unwrap();
        assert_eq!(
            conn.execute(
                "UPDATE functions SET signature = replace(signature, ?1, ?2)
                 WHERE name = 'app::malloc' AND instr(signature, ?1) > 0",
                [current, legacy],
            )
            .unwrap(),
            1
        );
        let out = dir.path().join(format!("mixed-{case}.db"));
        let report = merge_databases(
            &inputs,
            &MergeOptions {
                output: out.clone(),
                verbose: false,
            },
        )
        .unwrap();
        let merged = Connection::open(&out).unwrap();
        let strengths: (i64, i64) = merged
            .query_row(
                "SELECT count(*), coalesce(sum(b.is_weak), 0) FROM call_edges e
                 JOIN functions a ON a.id = e.caller_fn_id
                 JOIN functions b ON b.id = e.callee_fn_id
                 WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let unresolved_written_slot = legacy == "<specialized<int,?>>";
        assert_eq!(
            strengths,
            (1, i64::from(weak_caller && unresolved_written_slot)),
            "legacy input {legacy_input} with {legacy}"
        );
        assert_eq!(
            report.warnings.iter().any(|w| {
                w.kind == WarningKind::WeakOverride && w.symbol.as_deref() == Some("app::malloc")
            }),
            weak_caller && !unresolved_written_slot,
            "legacy input {legacy_input} with {legacy}",
        );
        assert_eq!(
            conn.execute(
                "UPDATE functions SET signature = replace(signature, ?1, ?2)
                 WHERE name = 'app::malloc' AND instr(signature, ?1) > 0",
                [legacy, current],
            )
            .unwrap(),
            1
        );
    }
}

#[test]
fn allocator_relinking_preserves_pack_length_with_unresolved_arguments() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, args, body, caller) in [
        ("one", "1", ";", "void one() { app::malloc<1>(0); }"),
        ("empty", "", ";", "void empty() { app::malloc<>(0); }"),
        ("two", "1, 2", ";", "void two() { app::malloc<1, 2>(0); }"),
        ("provider", "1, 1 + 1", " { return nullptr; }", ""),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("input.cpp"),
            format!(
                "namespace app {{
                    template<int... Ns> int* malloc(int);
                    template<> int* malloc<{args}>(int){body}
                }}
                {caller}"
            ),
        )
        .unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        inputs.push(db);
    }

    let out = dir.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let merged = Connection::open(out).unwrap();
    let mut stmt = merged
        .prepare(
            "SELECT a.name, b.signature FROM call_edges e
             JOIN functions a ON a.id = e.caller_fn_id
             JOIN functions b ON b.id = e.callee_fn_id
             WHERE b.name = 'app::malloc' AND b.is_defined = 1
             ORDER BY a.name, b.signature",
        )
        .unwrap();
    let targets: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        targets,
        [(
            "two".into(),
            "app::malloc(int) <specialized-pack<1,?>>".into()
        )]
    );
}

#[test]
fn allocator_pack_does_not_relink_to_fixed_arity_specializations() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            r#"
namespace app {
template<class... Ts> int* malloc(int, long*);
template<> int* malloc<int, long>(int, long*);
}
void run(long* arg) { app::malloc<int, long>(7, arg); }
"#,
        ),
        (
            "provider",
            r#"
namespace app {
template<class T, class U> int* malloc(T, U*);
template<> int* malloc<int>(int, long*) { return nullptr; }
}
"#,
        ),
        (
            "provider_full",
            r#"
namespace app {
template<class T, class U> int* malloc(T, U*);
template<> int* malloc<int, long>(int, long*) { return nullptr; }
}
"#,
        ),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("input.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        inputs.push(db);
    }
    let out = dir.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: out.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let merged = Connection::open(out).unwrap();
    let mut stmt = merged
        .prepare(
            "SELECT b.signature, b.is_defined, e.resolution FROM call_edges e
         JOIN functions a ON a.id = e.caller_fn_id
         JOIN functions b ON b.id = e.callee_fn_id
         WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.signature LIKE '%<specialized%'",
        )
        .unwrap();
    let targets: Vec<(String, i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(targets.len(), 1, "{targets:?}");
    let (signature, defined, resolution) = &targets[0];
    assert!(signature.contains("<specialized-pack<int,long>>"));
    assert_eq!((*defined, resolution.as_str()), (0, "external"));
}

#[test]
fn legacy_allocator_packs_prefer_strong_definitions() {
    for (arguments, spellings) in [
        ("", ["<specialized-pack<>>", "<specialized<>>"]),
        ("1", ["<specialized-pack<1>>", "<specialized<1>>"]),
    ] {
        check_legacy_allocator_pack_strength(arguments, spellings);
    }
}

fn check_legacy_allocator_pack_strength(arguments: &str, spellings: [&str; 2]) {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, attribute, caller) in [
        (
            "caller",
            "__attribute__((weak))",
            format!("void run() {{ app::malloc<{arguments}>(0); }}"),
        ),
        ("provider", "", String::new()),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("input.cpp"),
            format!(
                r#"
namespace app {{
template<int... Ns> int* malloc(int);
template<> {attribute} int* malloc<{arguments}>(int) {{ return nullptr; }}
template<> int* malloc<2>(int) {{ return nullptr; }}
}}
{caller}
"#
            ),
        )
        .unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        inputs.push(db);
    }
    for legacy_input in [0, 1] {
        let conn = Connection::open(&inputs[legacy_input]).unwrap();
        let update = "UPDATE functions SET signature = replace(signature, ?1, ?2)
                      WHERE name = 'app::malloc' AND instr(signature, ?1) > 0";
        assert_eq!(conn.execute(update, spellings).unwrap(), 1);
        let out = dir.path().join(format!("merged-{legacy_input}.db"));
        merge_databases(
            &inputs,
            &MergeOptions {
                output: out.clone(),
                verbose: false,
            },
        )
        .unwrap();
        let merged = Connection::open(out).unwrap();
        let mut stmt = merged
            .prepare(
                "SELECT b.signature, b.is_weak FROM call_edges e
             JOIN functions a ON a.id = e.caller_fn_id
             JOIN functions b ON b.id = e.callee_fn_id
             WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1",
            )
            .unwrap();
        let targets: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let provider_spelling = spellings[legacy_input];
        assert_eq!(
            targets,
            [(format!("app::malloc(int) {provider_spelling}"), 0)],
            "legacy input {legacy_input}"
        );
        assert_eq!(
            conn.execute(update, [spellings[1], spellings[0]]).unwrap(),
            1
        );
    }
}

#[test]
fn legacy_unknown_allocator_arguments_keep_fixed_and_empty_pack_candidates() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            "namespace app {
                template<class T> int* malloc(T*);
                template<> int* malloc<>(int*);
            }
            void run(int* p) { app::malloc<>(p); }",
        ),
        (
            "fixed",
            "namespace app {
                template<class T> int* malloc(T*);
                template<> int* malloc<int>(int*) { return nullptr; }
            }",
        ),
        (
            "pack",
            "namespace app {
                template<class... Ts> int* malloc(int*);
                template<> int* malloc<>(int*) { return nullptr; }
            }",
        ),
    ] {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&root, &db);
        if name == "caller" {
            let conn = Connection::open(&db).unwrap();
            assert_eq!(
                conn.execute(
                    "UPDATE functions SET signature = replace(signature, '<specialized-fixed<~>>', '<specialized>')
                     WHERE name = 'app::malloc' AND instr(signature, '<specialized-fixed<~>>') > 0",
                    [],
                )
                .unwrap(),
                1
            );
            trace_db::record_database_identity(&conn).unwrap();
        }
        inputs.push(db);
    }
    let output = dir.path().join("merged.db");
    merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let conn = Connection::open(output).unwrap();
    let targets: Vec<(String, String)> = conn
        .prepare(
            "SELECT b.signature, e.resolution FROM call_edges e
             JOIN functions a ON a.id = e.caller_fn_id
             JOIN functions b ON b.id = e.callee_fn_id
             WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1
             ORDER BY b.signature",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        targets,
        [
            (
                "app::malloc(int*) <specialized-fixed<int>> [refs=value]".into(),
                "ambiguous".into()
            ),
            (
                "app::malloc(int*) <specialized-pack<>> [refs=value]".into(),
                "ambiguous".into()
            ),
        ]
    );
}

#[test]
fn allocator_signature_versions_keep_shared_header_definition_origin() {
    check_allocator_header_origins(
        "template<int... Ns> int* malloc(int);",
        "malloc<>(int)",
        "app::malloc<>(0)",
        ["<specialized-pack<>>", "<specialized>"],
        false,
    );
    check_allocator_header_origins(
        "template<int... Ns> int* malloc(int);",
        "malloc<1>(int)",
        "app::malloc<1>(0)",
        ["<specialized-pack<1>>", "<specialized<1>>"],
        false,
    );
    check_allocator_header_origins(
        "template<class T, class U> int* malloc(T, U*);",
        "malloc<int>(int, long*)",
        "app::malloc<int>(0, static_cast<long*>(nullptr))",
        ["<specialized-fixed<int,~>>", "<specialized<int>>"],
        false,
    );
}

#[test]
fn allocator_signature_versions_report_distinct_strong_definitions() {
    check_allocator_header_origins(
        "template<int... Ns> int* malloc(int);",
        "malloc<1>(int)",
        "app::malloc<1>(0)",
        ["<specialized-pack<1>>", "<specialized<1>>"],
        true,
    );
    check_allocator_header_origins(
        "template<class T, class U> int* malloc(T, U*);",
        "malloc<int>(int, long*)",
        "app::malloc<int>(0, static_cast<long*>(nullptr))",
        ["<specialized-fixed<int,~>>", "<specialized<int>>"],
        true,
    );
}

fn check_allocator_header_origins(
    primary: &str,
    specialization: &str,
    call: &str,
    spellings: [&str; 2],
    distinct_origins: bool,
) {
    let dir = tempdir().unwrap();
    let shared_include = dir.path().join("include");
    let header = format!(
        "namespace app {{ {primary} template<> inline int* {specialization} {{ return nullptr; }} }}"
    );
    let mut inputs = Vec::new();
    for name in ["legacy", "current"] {
        let repo = dir.path().join(name);
        fs::create_dir(&repo).unwrap();
        let include = if distinct_origins {
            repo.join("include")
        } else {
            shared_include.clone()
        };
        fs::create_dir_all(&include).unwrap();
        fs::write(include.join("common.h"), &header).unwrap();
        fs::write(
            repo.join("main.cpp"),
            "#include \"common.h\"\nint main() {}\n",
        )
        .unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_executable(&repo, &include, &db, false);
        if name == "legacy" {
            rewrite_allocator_marker(&db, spellings[0], spellings[1]);
        }
        inputs.push(db);
    }
    let caller = dir.path().join("caller");
    fs::create_dir(&caller).unwrap();
    fs::write(
        caller.join("main.cpp"),
        format!("namespace app {{ {primary} template<> int* {specialization}; }} void run() {{ {call}; }}"),
    ).unwrap();
    let db = dir.path().join("caller.db");
    analyze_repo(&caller, &db);
    inputs.push(db);
    let output = dir.path().join("merged.db");
    let report = merge_databases(
        &inputs,
        &MergeOptions {
            output: output.clone(),
            verbose: false,
        },
    )
    .unwrap();
    let collisions = report
        .warnings
        .iter()
        .filter(|w| {
            w.kind == WarningKind::MultipleDefinitions && w.symbol.as_deref() == Some("app::malloc")
        })
        .count();
    assert_eq!(collisions, usize::from(distinct_origins), "{spellings:?}");
    assert_eq!(
        report.ambiguous_calls > 0,
        distinct_origins,
        "{spellings:?}"
    );
    let resolution = if distinct_origins {
        "ambiguous"
    } else {
        "direct"
    };
    let conn = Connection::open(output).unwrap();
    let images: i64 = conn.query_row(
        "SELECT count(DISTINCT b.target_id) FROM call_edges e
         JOIN functions a ON a.id = e.caller_fn_id
         JOIN functions b ON b.id = e.callee_fn_id
         WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1 AND e.resolution = ?1",
        [resolution],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(images, 2, "{spellings:?}");
}

fn rewrite_allocator_marker(db: &std::path::Path, old: &str, new: &str) {
    let conn = Connection::open(db).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE functions SET signature = replace(signature, ?1, ?2)
             WHERE name = 'app::malloc' AND instr(signature, ?1) > 0",
            [old, new],
        )
        .unwrap(),
        1
    );
    trace_db::record_database_identity(&conn).unwrap();
}

#[test]
fn legacy_unknown_allocator_definition_does_not_override_a_known_pack() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            "namespace app {
                template<class... Ts> int* malloc(int*);
                template<> __attribute__((weak)) int* malloc<>(int*) { return nullptr; }
            }
            void run(int* p) { app::malloc<>(p); }",
        ),
        (
            "provider",
            "namespace app {
                template<class T> int* malloc(T*);
                template<> int* malloc<>(int*) { return nullptr; }
            }",
        ),
    ] {
        let repo = dir.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("main.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        if name == "provider" {
            rewrite_allocator_marker(&db, "<specialized-fixed<~>>", "<specialized>");
        }
        inputs.push(db);
    }
    let output = dir.path().join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(output).unwrap();
    let targets: Vec<(String, i64)> = conn
        .prepare(
            "SELECT b.signature, b.is_weak FROM call_edges e
         JOIN functions a ON a.id = e.caller_fn_id
         JOIN functions b ON b.id = e.callee_fn_id
         WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        targets,
        [(
            "app::malloc(int*) <specialized-pack<>> [refs=value]".into(),
            1
        )]
    );
}

#[test]
fn allocator_fallback_replaces_weak_legacy_padding_alias() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, specialization, caller) in [
        (
            "caller",
            "template<> int* malloc<>(int*, long*);",
            "void run(int* p, long* q) { app::malloc<>(p, q); }",
        ),
        (
            "weak",
            "template<> __attribute__((weak)) int* malloc<int>(int*, long*) { return nullptr; }",
            "",
        ),
        (
            "strong",
            "template<> int* malloc<int>(int*, long*) { return nullptr; }",
            "",
        ),
        (
            "other",
            "template<int... Ns> int* malloc(int*, long*);
             template<> __attribute__((weak)) int* malloc<2>(int*, long*) { return nullptr; }",
            "",
        ),
    ] {
        let repo = dir.path().join(name);
        fs::create_dir(&repo).unwrap();
        let primary = if name == "other" {
            ""
        } else {
            "template<class T, class U> int* malloc(T*, U*);"
        };
        fs::write(
            repo.join("main.cpp"),
            format!("namespace app {{ {primary} {specialization} }}\n{caller}"),
        )
        .unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        if name == "caller" {
            rewrite_allocator_marker(&db, "<specialized-fixed<~,~>>", "<specialized>");
        } else if name == "weak" {
            rewrite_allocator_marker(&db, "<specialized-fixed<int,~>>", "<specialized<int>>");
        }
        inputs.push(db);
    }
    for count in [3, 4] {
        let output = dir.path().join(format!("merged-{count}.db"));
        merge_into(&inputs[..count], &output);
        let conn = Connection::open(output).unwrap();
        let targets: Vec<(String, i64)> = conn
            .prepare(
                "SELECT b.signature, b.is_weak FROM call_edges e
         JOIN functions a ON a.id = e.caller_fn_id
         JOIN functions b ON b.id = e.callee_fn_id
         WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1 ORDER BY b.signature",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut expected = vec![(
            "app::malloc(int*, long*) <specialized-fixed<int,~>> [refs=value,value]".into(),
            0,
        )];
        if count == 4 {
            expected.push((
                "app::malloc(int*, long*) <specialized-pack<2>> [refs=value,value]".into(),
                1,
            ));
        }
        assert_eq!(targets, expected);
    }
}

#[test]
fn legacy_allocator_pack_slot_does_not_override_fixed_padding() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            "namespace app {
                template<class T, class U> int* malloc(T, U*);
                template<> __attribute__((weak)) int* malloc<int>(int, long*) { return nullptr; }
            }
            void run(long* arg) { app::malloc<int>(7, arg); }",
        ),
        (
            "provider",
            "namespace app {
                template<class T, int... Ns> int* malloc(int, long*);
                template<> int* malloc<int, 1 + 1>(int, long*) { return nullptr; }
            }",
        ),
    ] {
        let repo = dir.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("main.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        if name == "provider" {
            rewrite_allocator_marker(&db, "<specialized-pack<int,?>>", "<specialized<int,?>>");
        }
        inputs.push(db);
    }
    let output = dir.path().join("merged.db");
    let report = merge_into(&inputs, &output);
    assert!(!report
        .warnings
        .iter()
        .any(|w| w.kind == WarningKind::WeakOverride));
    let conn = Connection::open(output).unwrap();
    let edges: (i64, i64) = conn
        .query_row(
            "SELECT count(*), coalesce(sum(b.is_weak), 0) FROM call_edges e
         JOIN functions a ON a.id = e.caller_fn_id
         JOIN functions b ON b.id = e.callee_fn_id
         WHERE a.name = 'run' AND b.name = 'app::malloc' AND b.is_defined = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(edges, (1, 1));
}

#[test]
fn short_legacy_allocator_pack_does_not_override_fixed_padding() {
    let dir = tempdir().unwrap();
    let mut inputs = Vec::new();
    for (name, source) in [
        (
            "caller",
            "namespace app {
            template<class T, class U> int* malloc(T, U*);
            template<> __attribute__((weak)) int* malloc<int>(int, long*) { return nullptr; }
        }
        void run(long* arg) { app::malloc<int>(7, arg); }",
        ),
        (
            "provider",
            "namespace app {
            template<class... Ts> int* malloc(int, long*);
            template<> int* malloc<int>(int, long*) { return nullptr; }
        }",
        ),
    ] {
        let repo = dir.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("main.cpp"), source).unwrap();
        let db = dir.path().join(format!("{name}.db"));
        analyze_repo(&repo, &db);
        if name == "provider" {
            rewrite_allocator_marker(&db, "<specialized-pack<int>>", "<specialized<int>>");
        }
        inputs.push(db);
    }
    let output = dir.path().join("merged.db");
    let report = merge_into(&inputs, &output);
    let conn = Connection::open(output).unwrap();
    let targets: Vec<(i64, String)> = conn
        .prepare(
            "SELECT b.is_weak, e.resolution FROM call_edges e
         JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id
         WHERE a.name='run' AND b.name='app::malloc' AND b.is_defined=1 ORDER BY b.is_weak",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(targets, [(0, "ambiguous".into()), (1, "ambiguous".into())]);
    assert!(!report
        .warnings
        .iter()
        .any(|w| w.kind == WarningKind::WeakOverride));
}

#[test]
fn allocator_relinking_retains_default_arguments_and_integral_type_evidence() {
    for (caller, provider, expected, defined, kind) in [
        (
            "template<class T, class U = int> int* malloc(int);
             template<> int* malloc<char, long>(int);
             void run() { malloc<char, long>(0); }",
            "template<class T, class U = int> int* malloc(int);
             template<> int* malloc<char>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<char,long>>",
            0,
            "external",
        ),
        (
            "template<class T, class U = int> int* malloc(int);
             template<> int* malloc<char, int>(int);
             void run() { malloc<char, int>(0); }",
            "template<class T, class U = int> int* malloc(int);
             template<> int* malloc<char>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<char,=int>>",
            1,
            "direct",
        ),
        (
            "template<unsigned N> int* malloc(int);
             template<> int* malloc<1>(int);
             void run() { malloc<1>(0); }",
            "template<auto N> int* malloc(int);
             template<> int* malloc<1>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<1>>",
            0,
            "external",
        ),
        (
            "template<class T> int* malloc(int);
             template<auto N> int* malloc(int);
             template<> int* malloc<1>(int);
             void run() { malloc<1>(0); }",
            "template<auto N> int* malloc(int);
             template<> int* malloc<1>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<1:Int>>",
            1,
            "direct",
        ),
        (
            "template<auto N> int* malloc(int);
             template<auto N, auto M> int* malloc(int);
             template<> int* malloc<1,2>(int);
             void run() { malloc<1,2>(0); }",
            "template<auto N, auto M> int* malloc(int);
             template<> int* malloc<1,2>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<1:Int,2:Int>>",
            1,
            "direct",
        ),
        (
            "template<class T, int N = 1> int* malloc(int);
             template<> int* malloc<char,2>(int);
             void run() { malloc<char,2>(0); }",
            "template<class T, int N = 1> int* malloc(int);
             template<> int* malloc<char>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<char,2>>",
            0,
            "external",
        ),
        (
            "template<class T, int N = 1> int* malloc(int);
             template<> int* malloc<char,1>(int);
             void run() { malloc<char,1>(0); }",
            "template<class T, int N = 1> int* malloc(int);
             template<> int* malloc<char>(int) { return nullptr; }",
            "app::malloc(int) <specialized-fixed<char,=1>>",
            1,
            "direct",
        ),
        (
            "template<auto N> int* malloc(int&);
             template<auto N> int* malloc(int&&);
             template<> int* malloc<1>(int&);
             void run(int& x) { malloc<1>(x); }",
            "template<auto N> int* malloc(int&);
             template<> int* malloc<1>(int&) { return nullptr; }",
            "app::malloc(int*) <specialized-fixed<1:Int>> [refs=&]",
            1,
            "direct",
        ),
        (
            "template<class T = int, class... Ts> int* malloc(int);
             template<> int* malloc<long>(int);
             void run() { malloc<long>(0); }",
            "template<class T = int, class... Ts> int* malloc(int);
             template<> int* malloc<>(int) { return nullptr; }",
            "app::malloc(int) <specialized-pack<long>>",
            0,
            "external",
        ),
        (
            "template<class T = int, class... Ts> int* malloc(int);
             template<> int* malloc<int>(int);
             void run() { malloc<int>(0); }",
            "template<class T = int, class... Ts> int* malloc(int);
             template<> int* malloc<>(int) { return nullptr; }",
            "app::malloc(int) <specialized-pack<=int>>",
            1,
            "direct",
        ),
        (
            "template<class T, class U = T, class... Ts> int* malloc(int);
             template<> int* malloc<char,long>(int);
             void run() { malloc<char,long>(0); }",
            "template<class T, class U = T, class... Ts> int* malloc(int);
             template<> int* malloc<char>(int) { return nullptr; }",
            "app::malloc(int) <specialized-pack<char,long>>",
            0,
            "external",
        ),
        (
            "template<auto N> int* malloc(int*);
             template<auto N> int* malloc(int*&&);
             template<> int* malloc<1>(int*);
             void run(int* x) { malloc<1>(x); }",
            "template<auto N> int* malloc(int*);
             template<> int* malloc<1>(int*) { return nullptr; }",
            "app::malloc(int*) <specialized-fixed<1:Int>> [refs=value]",
            1,
            "direct",
        ),
        (
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<long>();
             void run() { malloc<long>(); }",
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<>() { return nullptr; }",
            "app::malloc() <specialized-pack<long>>",
            0,
            "external",
        ),
        (
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<int>();
             void run() { malloc<int>(); }",
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<>() { return nullptr; }",
            "app::malloc() <specialized-pack<=int>>",
            1,
            "direct",
        ),
        (
            "template<class T, class U = int, class... Ts> int* malloc(T);
             template<> int* malloc<char,long>(char);
             void run() { malloc<char,long>('x'); }",
            "template<class T, class U = int, class... Ts> int* malloc(T);
             template<> int* malloc<>(char) { return nullptr; }",
            "app::malloc(char) <specialized-pack<char,long>>",
            0,
            "external",
        ),
        (
            "template<class T, class U = int, class... Ts> int* malloc(T);
             template<> int* malloc<char,int>(char);
             void run() { malloc<char,int>('x'); }",
            "template<class T, class U = int, class... Ts> int* malloc(T);
             template<> int* malloc<>(char) { return nullptr; }",
            "app::malloc(char) <specialized-pack<char,=int>>",
            1,
            "direct",
        ),
        (
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<char,long>(long*);
             void run(long* p) { malloc<char,long>(p); }",
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<>(long*) { return nullptr; }",
            "app::malloc(long*) <specialized-pack<char,long>> [refs=value]",
            0,
            "external",
        ),
        (
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<int,long,short>(long*, short*);
             void run(long* p, short* q) { malloc<int,long,short>(p,q); }",
            "template<class T = int, class... Ts> int* malloc(Ts*...);
             template<> int* malloc<>(long*, short*) { return nullptr; }",
            "app::malloc(long*, short*) <specialized-pack<=int,long,short>> [refs=value,value]",
            1,
            "direct",
        ),
    ] {
        let dir = tempdir().unwrap();
        let inputs =
            allocator_review_inputs(dir.path(), [("caller", caller), ("provider", provider)]);
        let output = dir.path().join("merged.db");
        merge_into(&inputs, &output);
        let conn = Connection::open(output).unwrap();
        let targets = allocator_review_targets(&conn);
        assert_eq!(targets, [(expected.into(), defined, 0, kind.into())]);
    }
}

#[test]
fn legacy_short_allocator_signature_keeps_default_candidate_and_unresolved_edge() {
    for (primary_parameters, kind, legacy_marker) in [
        ("class T, class U = int", "fixed", "<specialized<char>>"),
        (
            "class T, class U = int, class... Ts",
            "pack",
            "<specialized<char>>",
        ),
        (
            "class T, class U = int, class... Ts",
            "pack",
            "<specialized-pack<char>>",
        ),
    ] {
        let primary = format!("template<{primary_parameters}> int* malloc(int);");
        let caller = format!(
            "{primary}
             template<> int* malloc<char,int>(int);
             void run() {{ malloc<char,int>(0); }}"
        );
        for (provider_arguments, default_available) in
            [("char", true), ("char,long", false), ("char,int", false)]
        {
            let dir = tempdir().unwrap();
            let provider = format!(
                "{primary} template<> int* malloc<{provider_arguments}>(int) {{ return nullptr; }}"
            );
            let inputs =
                allocator_review_inputs(dir.path(), [("caller", &caller), ("provider", &provider)]);
            rewrite_allocator_marker(
                &inputs[0],
                &format!("<specialized-{kind}<char,int>>"),
                legacy_marker,
            );
            let output = dir.path().join("merged.db");
            merge_into(&inputs, &output);
            let conn = Connection::open(output).unwrap();
            let original = format!("app::malloc(int) {legacy_marker}");
            let expected = if default_available {
                vec![
                    (
                        format!("app::malloc(int) <specialized-{kind}<char,=int>>"),
                        1,
                        0,
                        "ambiguous".into(),
                    ),
                    (original, 0, 0, "ambiguous".into()),
                ]
            } else {
                vec![(original, 0, 0, "external".into())]
            };
            assert_eq!(
                allocator_review_targets(&conn),
                expected,
                "{kind}, {provider_arguments}"
            );
        }
    }
}

#[test]
fn legacy_unknown_allocator_list_keeps_candidates_and_the_unresolved_edge() {
    for (provider_args, provider_marker) in [("", "=int"), ("int", "int")] {
        let dir = tempdir().unwrap();
        let caller = "template<class T = long> int* malloc(int);
             template<> int* malloc<long>(int);
             void run() { malloc<long>(0); }";
        let provider = format!(
            "template<class T = int> int* malloc(int);
             template<> int* malloc<{provider_args}>(int) {{ return nullptr; }}"
        );
        let inputs =
            allocator_review_inputs(dir.path(), [("caller", caller), ("provider", &provider)]);
        rewrite_allocator_marker(&inputs[0], "<specialized-fixed<long>>", "<specialized>");
        let output = dir.path().join("merged.db");
        merge_into(&inputs, &output);
        let conn = Connection::open(output).unwrap();
        assert_eq!(
            allocator_review_targets(&conn),
            [
                (
                    format!("app::malloc(int) <specialized-fixed<{provider_marker}>>"),
                    1,
                    0,
                    "ambiguous".into()
                ),
                (
                    "app::malloc(int) <specialized>".into(),
                    0,
                    0,
                    "ambiguous".into()
                ),
            ],
            "{provider_args}"
        );
    }
}

#[test]
fn legacy_allocator_padding_does_not_prove_a_concrete_default() {
    for (provider_primary, provider_args, provider_type, marker) in [
        (
            "class T, class U = int",
            "char",
            "int",
            Some("fixed<char,=int>"),
        ),
        (
            "class T, class U = int",
            "char,int",
            "int",
            Some("fixed<char,int>"),
        ),
        ("class T, class U = int", "char,int", "long", None),
        ("class... Ts", "char,int", "int", None),
    ] {
        let dir = tempdir().unwrap();
        let caller = "template<class T, class U = long> int* malloc(int);
             template<> int* malloc<char,long>(int);
             void run() { malloc<char,long>(0); }";
        let provider = format!(
            "template<{provider_primary}> int* malloc({provider_type});
             template<> int* malloc<{provider_args}>({provider_type}) {{ return nullptr; }}"
        );
        let inputs =
            allocator_review_inputs(dir.path(), [("caller", caller), ("provider", &provider)]);
        rewrite_allocator_marker(
            &inputs[0],
            "<specialized-fixed<char,long>>",
            "<specialized-fixed<char,~>>",
        );
        let output = dir.path().join("merged.db");
        merge_into(&inputs, &output);
        let conn = Connection::open(output).unwrap();
        let original = "app::malloc(int) <specialized-fixed<char,~>>".into();
        let expected = if let Some(marker) = marker {
            vec![
                (
                    format!("app::malloc(int) <specialized-{marker}>"),
                    1,
                    0,
                    "ambiguous".into(),
                ),
                (original, 0, 0, "ambiguous".into()),
            ]
        } else {
            vec![(original, 0, 0, "external".into())]
        };
        assert_eq!(
            allocator_review_targets(&conn),
            expected,
            "{provider_primary}, {provider_args}, {provider_type}"
        );
    }
}

#[test]
fn exact_strong_allocator_precedes_an_incomplete_weak_candidate() {
    let dir = tempdir().unwrap();
    let primary = "template<class T, class U> int* malloc(T, U*);";
    let caller = format!(
        "{primary} template<> int* malloc<char,int>(char,int*);
         void run(int* p) {{ malloc<char,int>('x',p); }}"
    );
    let weak = format!(
        "{primary} template<> __attribute__((weak)) int* malloc<char,int>(char,int*) {{ return nullptr; }}"
    );
    let strong =
        format!("{primary} template<> int* malloc<char,int>(char,int*) {{ return nullptr; }}");
    let inputs = allocator_review_inputs(
        dir.path(),
        [("caller", &caller), ("weak", &weak), ("strong", &strong)],
    );
    rewrite_allocator_marker(
        &inputs[1],
        "<specialized-fixed<char,int>>",
        "<specialized-fixed<char,~>>",
    );

    let exact = "app::malloc(char, int*) <specialized-fixed<char,int>> [refs=-,value]";
    let padded = "app::malloc(char, int*) <specialized-fixed<char,~>> [refs=-,value]";
    let output = dir.path().join("merged.db");
    merge_into(&inputs[..2], &output);
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        allocator_review_targets(&conn),
        [
            (exact.into(), 0, 0, "ambiguous".into()),
            (padded.into(), 1, 1, "ambiguous".into()),
        ]
    );
    drop(conn);

    merge_into(&inputs, &output);
    let conn = Connection::open(&output).unwrap();
    assert_eq!(
        allocator_review_targets(&conn),
        [(exact.into(), 1, 0, "direct".into())]
    );
    drop(conn);

    let input = Connection::open(&inputs[1]).unwrap();
    assert_eq!(
        input
            .execute(
                "UPDATE functions SET is_weak = 0 WHERE signature = ?1 AND is_weak = 1",
                [padded],
            )
            .unwrap(),
        1
    );
    trace_db::record_database_identity(&input).unwrap();
    drop(input);
    merge_into(&inputs, &output);
    let conn = Connection::open(output).unwrap();
    let mut targets = allocator_review_targets(&conn);
    targets.sort_unstable();
    assert_eq!(
        targets,
        [
            (exact.into(), 0, 0, "ambiguous".into()),
            (exact.into(), 1, 0, "ambiguous".into()),
            (padded.into(), 1, 0, "ambiguous".into()),
        ]
    );
}

#[test]
fn legacy_short_allocator_unresolved_prefix_keeps_only_default_candidates() {
    for (provider_args, default_available) in [("2", true), ("2,int", false)] {
        let dir = tempdir().unwrap();
        let caller = "template<int N, class T = int> int* malloc(int);
             template<> int* malloc<2,int>(int);
             void run() { malloc<2,int>(0); }";
        let provider = format!(
            "template<int N, class T = int> int* malloc(int);
             template<> int* malloc<{provider_args}>(int) {{ return nullptr; }}"
        );
        let inputs =
            allocator_review_inputs(dir.path(), [("caller", caller), ("provider", &provider)]);
        rewrite_allocator_marker(&inputs[0], "<specialized-fixed<2,int>>", "<specialized<?>>");
        let output = dir.path().join("merged.db");
        merge_into(&inputs, &output);
        let conn = Connection::open(output).unwrap();
        let original = "app::malloc(int) <specialized<?>>".into();
        let expected = if default_available {
            vec![
                (
                    "app::malloc(int) <specialized-fixed<2,=int>>".into(),
                    1,
                    0,
                    "ambiguous".into(),
                ),
                (original, 0, 0, "ambiguous".into()),
            ]
        } else {
            vec![(original, 0, 0, "external".into())]
        };
        assert_eq!(allocator_review_targets(&conn), expected, "{provider_args}");
    }
}

#[test]
fn zero_parameter_allocator_pack_prefers_the_strong_definition() {
    let dir = tempdir().unwrap();
    let inputs = allocator_review_inputs(
        dir.path(),
        [
            (
                "weak",
                "template<class... T> void* malloc(T*...);
                  template<> __attribute__((weak)) void* malloc<>() { return nullptr; }
                  void run() { malloc<>(); }",
            ),
            (
                "strong",
                "template<class... T> void* malloc(T*...);
                    template<> void* malloc<>() { return nullptr; }",
            ),
        ],
    );
    let output = dir.path().join("merged.db");
    merge_into(&inputs, &output);
    let conn = Connection::open(output).unwrap();
    assert_eq!(
        allocator_review_targets(&conn),
        [(
            "app::malloc() <specialized-pack<>>".into(),
            1,
            0,
            "direct".into()
        ),]
    );
}

fn allocator_review_inputs<const N: usize>(
    dir: &std::path::Path,
    sources: [(&str, &str); N],
) -> Vec<std::path::PathBuf> {
    sources
        .into_iter()
        .map(|(name, source)| {
            let repo = dir.join(name);
            fs::create_dir(&repo).unwrap();
            fs::write(
                repo.join("main.cpp"),
                format!("namespace app {{ {source} }}"),
            )
            .unwrap();
            let db = dir.join(format!("{name}.db"));
            analyze_repo(&repo, &db);
            db
        })
        .collect()
}

fn allocator_review_targets(conn: &Connection) -> Vec<(String, i64, i64, String)> {
    conn.prepare(
        "SELECT b.signature, b.is_defined, b.is_weak, e.resolution FROM call_edges e
         JOIN functions a ON a.id=e.caller_fn_id JOIN functions b ON b.id=e.callee_fn_id
         WHERE a.name='app::run' AND b.name='app::malloc' AND instr(b.signature, '<specialized') > 0
         ORDER BY b.signature, b.is_weak",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}
