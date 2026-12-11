"""Pair Windows release measurements for local callback fields."""

import argparse
import ctypes
from ctypes import wintypes
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import time


class Counters(ctypes.Structure):
    _fields_ = [("size", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
        (name, ctypes.c_size_t)
        for name in ("peak", "working", "peak_paged", "paged", "peak_nonpaged",
                     "nonpaged", "pagefile", "peak_pagefile")
    ]


def measure(binary, root, db, flags):
    env = dict(os.environ)
    env.pop("TRACE_SOLVE_BUDGET_POPS", None)
    command = [str(binary), "analyze", str(root), "-o", str(db), "--jobs", "8",
               "--solve-budget-pops", "0", "--solve-budget-secs", "0", *flags]
    with db.with_suffix(".log").open("wb") as log:
        started = time.perf_counter()
        process = subprocess.Popen(command, cwd=root, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            status = process.wait(timeout=300)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise SystemExit(f"Timeout: {db.name}")
        elapsed = time.perf_counter() - started
        counters = Counters()
        counters.size = ctypes.sizeof(counters)
        query = ctypes.WinDLL("psapi", use_last_error=True).GetProcessMemoryInfo
        query.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
        if not query(int(process._handle), ctypes.byref(counters), counters.size):
            raise ctypes.WinError(ctypes.get_last_error())
    if status:
        raise SystemExit(f"Exit {status}: {db.name}")
    with sqlite3.connect(db) as conn:
        options = json.loads(conn.execute("SELECT options_json FROM analysis_run").fetchone()[0])
        edges = dict(conn.execute("SELECT resolution,count(*) FROM raw_call_edges GROUP BY resolution"))
        fields = dict(conn.execute("SELECT detail,count(*) FROM flow_nodes WHERE detail IN ('field','field_summary') GROUP BY detail"))
        args, = conn.execute("SELECT count(*) FROM raw_arg_flow_edges").fetchone()
        unrecorded, = conn.execute("SELECT count(*) FROM flow_memory_access WHERE cell_node IS NULL").fetchone()
    if options["solver_partial"]:
        raise SystemExit(f"Partial solve: {db.name}")
    log_text = db.with_suffix(".log").read_text(encoding="utf-8", errors="replace")
    phases = {name: float(value) for name, value in re.findall(r"^(index|analyze|export): ([\d.]+)s", log_text, re.M)}
    return dict(wall=elapsed, peak_mib=counters.peak / 2**20, db_mib=db.stat().st_size / 2**20,
                phases=phases, pops=options["solver_pops"], edges=edges, fields=fields,
                argument_rows=args, unrecorded=unrecorded)


def verify_local_targets(db, size, fields):
    expected = {(f"entry_{i}", f"callback_{i}") for i in range(size)}
    with sqlite3.connect(db) as conn:
        rows = conn.execute("""
            SELECT src.name, dst.name FROM raw_call_edges e
            JOIN raw_functions src ON src.id = e.caller_fn_id
            JOIN raw_functions dst ON dst.id = e.callee_fn_id
            WHERE e.resolution = 'indirect'
        """).fetchall()
    if len(rows) != size or set(rows) != expected or fields != {"field": size}:
        raise SystemExit(f"Unexpected callback targets or field cells: {db.name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path, help="new directory for databases, logs, and JSONL")
    parser.add_argument("names", nargs="+", help="corpus keys, or one name for a generated case")
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--corpus-base", type=Path, default=Path("target/eval-corpora"))
    parser.add_argument("--runs", type=int, default=5, help="per binary after one warm-up each")
    parser.add_argument("--canonical", action="store_true")
    parser.add_argument("--synthetic-size", type=int)
    opts = parser.parse_args()
    if os.name != "nt":
        parser.error("the peak working-set sampler requires Windows")
    if opts.runs < 1 or (opts.synthetic_size is not None and opts.synthetic_size < 1):
        parser.error("run and object counts must be positive")
    if opts.synthetic_size and (opts.canonical or len(opts.names) != 1):
        parser.error("use one name and omit --canonical for a generated case")
    if len(set(opts.names)) != len(opts.names) or any(
        not re.fullmatch(r"[A-Za-z0-9_-]+", name) for name in opts.names
    ):
        parser.error("workload names must be unique and use only letters, digits, hyphens, or underscores")
    out = opts.out.resolve()
    if out.exists():
        parser.error(f"output directory already exists: {out}")
    calls = [("baseline", opts.baseline.resolve()), ("hybrid", opts.candidate.resolve())]
    for _, binary in calls:
        if not binary.is_file():
            parser.error(f"binary not found: {binary}")
    scripts = Path(__file__).resolve().parent
    expectations = "eval_expected_canonical.json" if opts.canonical else "eval_expected.json"
    expected = json.loads((scripts / expectations).read_text(encoding="utf-8"))
    if not opts.synthetic_size and any(name not in expected["corpora"] for name in opts.names):
        parser.error("unknown corpus key")
    out.mkdir(parents=True)
    for name in opts.names:
        if opts.synthetic_size:
            sources = out / f"{name}-sources"
            sources.mkdir()
            for start in range(0, opts.synthetic_size, 100):
                text = ["struct Ops { void (*run)(void); };\n"]
                for i in range(start, min(start + 100, opts.synthetic_size)):
                    text.append(f"static void callback_{i}(void) {{}}\n"
                                f"void entry_{i}(void) {{ struct Ops obj = {{callback_{i}}}; obj.run(); }}\n")
                (sources / f"source{start}.c").write_text("".join(text), encoding="utf-8")
            flags = []
        else:
            entry = expected["corpora"][name]
            sources = opts.corpus_base.resolve() / entry["dir"]
            rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=sources, text=True).strip()
            dirty = subprocess.check_output(["git", "status", "--porcelain"], cwd=sources, text=True)
            if rev != entry["rev"] or dirty:
                raise SystemExit(f"Unexpected input: {sources}")
            flags = expected.get("analyze_args", []) + entry.get("analyze_args", [])
        for run in range(opts.runs + 1):
            for kind, binary in calls if run % 2 == 0 else reversed(calls):
                db = out / f"{name}-{kind}-{run}.db"
                metrics = measure(binary, sources, db, flags)
                if opts.synthetic_size and kind == "hybrid":
                    verify_local_targets(db, opts.synthetic_size, metrics["fields"])
                row = dict(name=name, run=run, warmup=run == 0, binary=kind, **metrics)
                with (out / "results.jsonl").open("a", encoding="utf-8") as output:
                    print(json.dumps(row), file=output)
                print(row, flush=True)


if __name__ == "__main__":
    main()
