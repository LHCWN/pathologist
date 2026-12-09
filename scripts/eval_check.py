#!/usr/bin/env python3
"""Regression checker for the trace pipeline on the production eval corpora.

Re-analyzes each pinned corpus fresh with the release binary,
after verifying the checkout is clean and at the revision pinned in
the selected expectations file (corpus base: --corpus-base, $TRACE_CORPUS_BASE, or ~),
then asserts:

1. Global metrics (files, functions, call edges by resolution, arg-flow,
   diagnostics, dlsym PAG edges) against the selected expectations.
   Correctness numbers (diagnostics, dlsym, indirect edges) must match EXACTLY;
   bulk totals (functions/edges/arg-flow) use a tolerance band because the
   parallel index drifts a little between runs.
2. Per-case dispatch-site checks: the number of distinct callee NAMES a hub /
   virtual / fn-ptr dispatch site resolves to (exact) -- these are the
   eval-report correctness invariants.
3. Production probes for the new C++ features (overload groups, template
   member calls) plus calibration probes (external-class sites that must stay
   unresolved rather than degrading into noise edges).

A snapshot holds two call graphs: the complete graph in its `raw_*` relations
and the lambda-free projection under the public names. Globals, sites and
probes measure the complete graph, which their expectations were captured on,
through the same temporary aliases as `trace_db::use_raw_relations`. The
`public_*` globals and any site or probe marked `"relations": "public"` read the
public relations instead, so the projection stays measured.

Exit 0 when every check passes; non-zero otherwise. Uses only the stdlib.

A run pins `TRACE_SOLVE_BUDGET_POPS` when the expectations file sets
`budget_pops` or `--budget` is given (`0` = unlimited). Otherwise the analyzer's
derived default, which scales with the PAG constraint count, is used; that is
what the canonical profile relies on so every corpus reaches a fixpoint.

Usage:
    python3 scripts/fetch_corpora.py      # once: check the pinned corpus revisions out
    python3 scripts/eval_check.py [--bin target/release/trace] [--jobs 8]
        [--budget POPS] [--outdir /tmp/eval_check] [--expected scripts/eval_expected.json]
        [--corpus-base DIR] [--skip-rev-check] [--allow-dirty]
    python3 scripts/eval_check.py --expected scripts/eval_expected_canonical.json
"""

import argparse
import json
import os
import sqlite3
import subprocess
import traceback
import sys
from pathlib import Path

from analysis_sqlite import quote_identifier, relation_types

FAILS = 0
CHECKS = 0
# Expectation mismatches (FAILS) and setup/execution errors are different
# outcomes and get different exit codes: 0 clean, 1 some expectation missed,
# 2 the run could not be trusted at all (corpus missing / at the wrong
# revision / dirty, or `trace analyze` failed). A baseline binary is *meant*
# to miss the current expectations, so tooling that compares two binaries
# tolerates 1 on that side but must still abort on 2.
SETUP_ERRORS = 0
# What the globals, sites and probes read; a projected snapshot must hold all
# of them, or a check would silently measure a public relation instead.
REQUIRED_RAW_RELATIONS = frozenset({
    "raw_files", "raw_functions", "raw_call_sites", "raw_call_edges",
    "raw_arg_flow_edges", "raw_diagnostics", "raw_flow_edges",
    "raw_flow_nodes", "raw_flow_origins", "raw_variables"})


def log(level, text):
    marker = {"ok": "  ok", "warn": " warn", "fail": "FAIL", "info": "  .."}[level]
    print(f"{marker}  {text}")


def run(cmd, cwd, env):
    proc = subprocess.run(
        cmd, cwd=str(cwd), env=env, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=1800)
    if proc.returncode != 0:
        # cmd[0] is a resolved Path; joining it raw raised TypeError and
        # replaced the diagnostic with a traceback.
        printable = " ".join(str(part) for part in cmd)
        log("fail", f"command failed rc={proc.returncode}: {printable}\n{proc.stdout[-2000:]}")
    return proc


def corpus_base(explicit=None):
    return Path(os.path.expanduser(explicit or os.environ.get("TRACE_CORPUS_BASE", "~")))


def git_output(args, cwd):
    proc = subprocess.run(["git", *args], cwd=str(cwd), text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return proc.stdout.strip() if proc.returncode == 0 else None


def checkout_matches(root, spec, skip_rev_check=False, allow_dirty=False):
    """The checkout under `root` must be at the pinned `rev` with a clean
    worktree (analysis discovers files from the worktree, so edits or
    untracked sources change the counts as much as a different revision).
    Returns whether the corpus should be analyzed; a problem counts as a
    failure unless the matching override downgrades it to a warning."""
    global FAILS, CHECKS, SETUP_ERRORS
    CHECKS += 1
    if not root.is_dir():
        log("fail", f"{spec['name']}: {root} is missing (run scripts/fetch_corpora.py)")
        SETUP_ERRORS += 1
        return False
    problems = []
    head = git_output(["rev-parse", "HEAD"], root)
    if head != spec["rev"]:
        problems.append((skip_rev_check,
                         f"at {head or 'no git HEAD'}, pinned {spec['rev']} "
                         f"(scripts/fetch_corpora.py --update)"))
    status = git_output(["status", "--porcelain"], root)
    if status:
        problems.append((allow_dirty,
                         f"worktree has local changes ({len(status.splitlines())} paths "
                         f"in `git status --porcelain`)"))
    if not problems:
        log("ok", f"{spec['name']}: clean checkout at pinned {spec['rev'][:12]}")
        return True
    proceed = all(overridden for overridden, _ in problems)
    if not proceed:
        SETUP_ERRORS += 1
    for overridden, text in problems:
        log("warn" if overridden else "fail", f"{spec['name']}: {root} {text}"
            + (" — analyzing anyway" if overridden else ""))
    return proceed


def analyze(trace_bin, corpus, spec, root, outdir, env, jobs, mode_args):
    db = Path(outdir) / f"eval_check_{corpus}.db"
    log("info", f"analyzing {spec['name']} -> {db}")
    proc = run(
        [trace_bin, "analyze", str(root), "-o", str(db), "--jobs", str(jobs),
         *mode_args, *spec.get("analyze_args", [])],
        root, env)
    if proc.returncode != 0 or not db.exists():
        global SETUP_ERRORS
        log("fail", f"{corpus}: analyze produced no DB")
        SETUP_ERRORS += 1
        return None
    return db


def connect(db, relations="raw"):
    """Open `db` on one of its call graphs. A snapshot without `raw_*`
    relations stores its complete graph under the public names, so both
    graphs read the same rows there. Probe paths use forward slashes on all hosts."""
    if relations not in ("raw", "public"):
        raise ValueError(f"unknown relations {relations!r} (want 'raw' or 'public')")
    con = sqlite3.connect(str(db))
    files_relation = "files"
    if relations == "raw":
        names = relation_types(con)
        missing = REQUIRED_RAW_RELATIONS - names.keys()
        if "lambda_owners" in names and missing:
            con.close()
            raise ValueError(f"{db}: incomplete raw graph, missing {sorted(missing)}")
        for name in names:
            if name == "raw_files":
                files_relation = name
            elif name.startswith("raw_") and not name.startswith("raw_preimage_"):
                alias = quote_identifier(name.removeprefix("raw_"))
                con.execute(f"CREATE TEMP VIEW {alias} AS SELECT * FROM main.{quote_identifier(name)}")
    # Expectations use slash-delimited project-relative suffixes on every host.
    # Keep the original paths on disk and in the qualified main relations.
    fields = ["replace(path, char(92), '/') AS path" if row[1] == "path" else quote_identifier(row[1])
              for row in con.execute(f"PRAGMA main.table_info({files_relation})")]
    if fields:
        con.execute(f"CREATE TEMP VIEW files AS SELECT {','.join(fields)} FROM main.{files_relation}")
    return con


def globals_from_db(db):
    con = connect(db)
    cur = con.cursor()
    out = {}
    out["files"] = cur.execute("SELECT COUNT(*) FROM files").fetchone()[0]
    out["functions_total"], out["functions_defined"], out["functions_external"] = cur.execute(
        "SELECT COUNT(*), SUM(is_defined), SUM(1 - is_defined) FROM functions").fetchone()
    edges = dict(cur.execute(
        "SELECT resolution, COUNT(*) FROM call_edges GROUP BY resolution").fetchall())
    out["edges_total"] = sum(edges.values())
    out["edges_direct"] = edges.get("direct", 0)
    out["edges_indirect"] = edges.get("indirect", 0)
    out["edges_external"] = edges.get("external", 0)
    out["edges_ipc"] = edges.get("ipc", 0)
    out["edges_unknown"] = {k: v for k, v in edges.items()
                            if k not in ("direct", "indirect", "external", "ipc")}
    out["diagnostics"] = cur.execute("SELECT COUNT(*) FROM diagnostics").fetchone()[0]
    relations = relation_types(con)
    if "arg_flow_edges" in relations:
        out["arg_flow_edges"] = cur.execute("SELECT COUNT(*) FROM arg_flow_edges").fetchone()[0]
    if "flow_edges" in relations:
        out["dlsym_edges"] = cur.execute(
            "SELECT COUNT(*) FROM flow_edges WHERE kind LIKE '%dlsym%'").fetchone()[0]
    con.close()
    con = connect(db, "public")
    out["public_functions_total"] = con.execute("SELECT COUNT(*) FROM functions").fetchone()[0]
    out["public_edges_total"] = con.execute("SELECT COUNT(*) FROM call_edges").fetchone()[0]
    con.close()
    return out


def check_global(name, got, spec):
    global FAILS, CHECKS
    CHECKS += 1
    platform_values = spec.get("platform_values", {})
    want = platform_values[sys.platform] if sys.platform in platform_values else spec.get("value")
    if want is None:
        log("fail", f"{name}: no expectation for platform {sys.platform!r}")
        FAILS += 1
        return
    if spec["cmp"] == "exact":
        ok = got == want
        log("ok" if ok else "fail",
            f"{name}: {got} (expected exactly {want})")
    elif spec["cmp"] == "band":
        ok = abs(got - want) <= spec["tol"]
        log("ok" if ok else "fail",
            f"{name}: {got} (expected {want} +- {spec['tol']})")
    elif spec["cmp"] == "min":
        ok = got >= want
        log("ok" if ok else "fail",
            f"{name}: {got} (expected >= {want})")
    else:
        ok = False
        log("fail", f"{name}: unknown cmp {spec['cmp']}")
    if not ok:
        FAILS += 1


def check_site(db, site):
    global FAILS, CHECKS
    CHECKS += 1
    # Macro-body calls use their replacement-list spelling as the request
    # position and retain the invocation separately. Dispatch probes name the
    # caller's source line, so filter on the invocation when one exists.
    line_filter = (
        "AND COALESCE(cs.expansion_line, cs.line) = :line"
        if site.get("line") else "")
    res_filter = "AND e.resolution = :res" if site.get("resolution") not in (None, "all") else ""
    file_filter = "AND f.path LIKE :file" if site.get("caller_file") else ""
    args = {"caller": site["caller"], "line": site.get("line", 0),
            "res": site.get("resolution", ""), "file": site.get("caller_file", "")}
    sql = f"""
        SELECT COUNT(DISTINCT tf.name)
        FROM call_sites cs
        JOIN call_edges e ON e.call_site_id = cs.id
        JOIN functions cf ON cf.id = cs.caller_fn_id
        JOIN files f ON f.id = cf.file_id
        JOIN functions tf ON tf.id = e.callee_fn_id
        WHERE cf.name LIKE :caller {line_filter} {res_filter} {file_filter}"""
    con = connect(db, site.get("relations", "raw"))
    got = con.execute(sql, args).fetchone()[0]
    con.close()
    ok = got == site["expected"]
    log("ok" if ok else "fail",
        f"{site['case']}: {got} targets (expected {site['expected']})"
        + (f" at line {site['line']}" if site.get("line") else ""))
    if not ok:
        FAILS += 1


def check_probe(db, probe):
    global FAILS, CHECKS
    CHECKS += 1
    con = connect(db, probe.get("relations", "raw"))
    got = con.execute(probe["sql"]).fetchone()[0]
    con.close()
    want = probe["value"]
    if probe["cmp"] == "exact":
        ok = got == want
        log("ok" if ok else "fail", f"{probe['name']}: {got} (expected exactly {want})")
    elif probe["cmp"] == "band":
        ok = abs(got - want) <= probe["tol"]
        log("ok" if ok else "fail",
            f"{probe['name']}: {got} (expected {want} +- {probe['tol']})")
    elif probe["cmp"] == "min":
        ok = got >= want
        log("ok" if ok else "fail", f"{probe['name']}: {got} (expected >= {want})")
    else:
        ok = False
        log("fail", f"{probe['name']}: unknown cmp {probe['cmp']}")
    if not ok:
        FAILS += 1


def solve_budget(expected, explicit):
    """The pop budget to pin for this run, or None for the derived default.

    An expectations file's `budget_pops` wins, including `0` (unlimited); a
    `null`/absent value falls back to an explicit `--budget`. With neither, the
    analyzer derives a budget that scales with the PAG and reaches a fixpoint.
    """
    pinned = expected.get("budget_pops")
    return explicit if pinned is None else pinned


def apply_budget_env(env, budget):
    """Pin the solver pop budget in `env`, or clear an inherited override."""
    if budget is None:
        env.pop("TRACE_SOLVE_BUDGET_POPS", None)
    else:
        env["TRACE_SOLVE_BUDGET_POPS"] = str(budget)
    return env


def main():
    global FAILS, CHECKS
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default="target/release/trace.exe" if os.name == "nt" else "target/release/trace")
    ap.add_argument("--jobs", type=int, help="override the jobs set in the expectations file (default 8)")
    ap.add_argument("--budget", type=int, default=None,
                    help="explicit solver pop budget when the expectations file does not pin one "
                         "(0 = unlimited; omit to use the analyzer's derived default)")
    ap.add_argument("--outdir", default="/tmp/eval_check")
    ap.add_argument("--expected", default="scripts/eval_expected.json")
    ap.add_argument("--corpus-base",
                    help="directory holding the corpus checkouts (default $TRACE_CORPUS_BASE or ~)")
    ap.add_argument("--skip-rev-check", action="store_true",
                    help="warn instead of fail when a checkout is not at the pinned revision")
    ap.add_argument("--allow-dirty", action="store_true",
                    help="warn instead of fail when a checkout has local changes or untracked files")
    ap.add_argument("corpora", nargs="*",
                    help="subset of corpora in the expectations file; default all")
    args = ap.parse_args()

    trace_bin = Path(os.path.expanduser(args.bin)).resolve()
    if not trace_bin.exists():
        log("fail", f"binary not found: {trace_bin} (build with cargo build --release)")
        sys.exit(2)

    with open(args.expected, encoding="utf-8") as fh:
        expected = json.load(fh)

    outdir = Path(args.outdir).expanduser().resolve()
    outdir.mkdir(parents=True, exist_ok=True)
    base = corpus_base(args.corpus_base).resolve()

    env = dict(os.environ)
    apply_budget_env(env, solve_budget(expected, args.budget))

    corpus_names = args.corpora or list(expected["corpora"].keys())
    for corpus in corpus_names:
        spec = expected["corpora"].get(corpus)
        if spec is None:
            log("fail", f"unknown corpus {corpus!r} (have {list(expected['corpora'])})")
            sys.exit(2)
        root = base / spec["dir"]
        if not checkout_matches(root, spec, args.skip_rev_check, args.allow_dirty):
            continue
        jobs = args.jobs if args.jobs is not None else spec.get("jobs", expected.get("jobs", 8))
        db = analyze(trace_bin, corpus, spec, root, outdir, env, jobs, expected.get("analyze_args", []))
        if db is None:
            continue
        log("info", f"== {spec['name']}")
        got = globals_from_db(db)
        if got["edges_unknown"]:
            log("warn", f"unexpected edge resolutions: {got['edges_unknown']}")
        for key, s in spec["globals"].items():
            if key not in got:
                log("fail", f"missing global {key}")
                FAILS += 1
                continue
            check_global(key, got[key], s)
        for site in spec.get("sites", []):
            check_site(db, site)
        for probe in spec.get("probes", []):
            check_probe(db, probe)

    log("info", "")
    if SETUP_ERRORS:
        log("info", f"ERROR: {CHECKS} checks, {FAILS} failures, "
                    f"{SETUP_ERRORS} setup/execution errors — results are not usable")
        sys.exit(2)
    log("info", f"{'PASS' if FAILS == 0 else 'FAIL'}: {CHECKS} checks, {FAILS} failures")
    sys.exit(1 if FAILS else 0)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # Anything unexpected -- a `trace analyze` timeout, a SQLite error
        # reading a generated DB, malformed expectation JSON -- would
        # otherwise leave Python's default exit 1, which is the code that
        # means "an expectation was missed" and that a baseline comparison
        # deliberately tolerates. A crash is never a usable result, so it
        # exits 2 like the other unusable-run cases. `sys.exit` raises
        # SystemExit (not an Exception), so the real exit codes pass through.
        traceback.print_exc()
        log("fail", "unexpected error; the run produced no usable result")
        sys.exit(2)
