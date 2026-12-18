"""Check Runtime Core bridge evidence on seven files without a build or SDK."""

import argparse
from contextlib import closing
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile


PLUGIN = "plugins/ets/runtime/interop_js"
SDK_TEST = "plugins/ets/tests/interop_js/load_dynamic_sdk/load_sdk_class"
FILES = [
    f"{PLUGIN}/BUILD.gn",
    f"{PLUGIN}/ets_vm_plugin.cpp",
    "plugins/ets/stdlib/native/core/intl_number_format.cpp",
    "plugins/ets/stdlib/std/core/Intl.ats",
    "tests/vm-benchmarks/src/vmb/resources/interop/InteropRunner.js",
    f"{SDK_TEST}/load_sdk_class_test.js",
    f"{SDK_TEST}/esvalue_load_sdk_class.ats",
]


def check(bundle):
    with closing(sqlite3.connect(bundle / "trace.meta.db")) as db:
        db.execute("ATTACH ? AS ecma", (str(bundle / "trace.ecma.db"),))
        db.execute("ATTACH ? AS native", (str(bundle / "trace.cxx.db"),))
        rows = db.execute("""
            SELECT b.kind, s.owner, e.qualified_name, n.name, s.line, s.col
            FROM language_bridges b JOIN bridge_sites s ON s.bridge_id = b.id
            JOIN ecma.functions e ON e.id = b.caller_fn_id
            JOIN native.raw_functions n ON n.id = b.callee_fn_id
            ORDER BY 1,2,3,4,5,6
        """).fetchall()
        ani = {name for k, owner, name, *_ in rows
               if k == "ani" and owner == "std.core.Intl.NumberFormat"}
        napi = {(name.split("#")[-1], target) for k, owner, name, target, *_ in rows
                if k == "napi" and owner == "ets_interop_js_napi"}
        if len(ani) != 16 or napi != {
            ("createRuntime", "ark::ets::interop::js::CreateRuntimeViaAni"),
            ("getFunction", "ark::ets::interop::js::GetEtsFunction"),
            ("getClass", "ark::ets::interop::js::GetEtsClass"),
        }:
            raise SystemExit(f"Unexpected registrations {rows}")
        calls = db.execute("""
            SELECT count(*) FROM ecma.call_edges e
            JOIN ecma.functions f ON f.id = e.callee_fn_id
            JOIN ecma.functions c ON c.id = e.caller_fn_id
            WHERE c.name = 'runTest' AND f.name = 'test_load_hashmap' AND f.is_defined
        """).fetchone()[0]
        if calls != 1:
            raise SystemExit(f"Expected one JS to ArkTS callback, got {calls}")
        return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runtime", type=Path)
    parser.add_argument("--bin", type=Path, default=Path("target/debug/trace"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as scratch:
        root = Path(scratch)
        src = root / "src"
        src.mkdir()
        for file in FILES:
            shutil.copyfile(args.runtime / "static_core" / file, src / Path(file).name)

        def run(*command):
            subprocess.run([args.bin, *command], check=True, timeout=60)

        run("analyze", src, "--jobs", "1", "--ecma-all", "--bundle", root / "mixed")
        for language in ("cxx", "ecma"):
            run("analyze", src, "--jobs", "1", "--languages", language,
                "--emit-bridge-facts", "-o", root / f"{language}.db")
        src.rename(root / "hidden")
        run("merge", "--cxx", root / "cxx.db", "--ecma", root / "ecma.db",
            "--bundle", root / "offline")
        if check(root / "mixed") != check(root / "offline"):
            raise SystemExit("Registration positions or endpoints differ after linking")
        print("Verified 16 ANI and 3 NAPI endpoints and the JS to ArkTS call in both bundles")


if __name__ == "__main__":
    main()
