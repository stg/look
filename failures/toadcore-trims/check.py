"""Check that the trims survive at assembly and part scale."""

import argparse
import json
import os
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from support import record, run, temporary


def diagnostics(log):
    for line in log.splitlines():
        if line.startswith("{") and line.endswith("}"):
            data = json.loads(line)
            if "source_face_id" in data:
                yield data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--look-exe", type=Path, required=True)
    args = parser.parse_args()
    executable = args.look_exe.resolve(strict=True)
    # Each input path is new, so no inspection cache entry can hide a refusal.
    os.environ.pop("TRUCK_FACE_DIAG_JSONL", None)
    os.environ.pop("TRUCK_FACE_DIAG", None)
    failed = False
    for name in ("spline-corner", "planar-trim"):
        coarse = (HERE / f"{name}.stepdata").read_text(encoding="utf-8")
        fine = coarse
        for old, new in (
            ("(166.,166.,166.)", "(0.,0.,0.)"),
            ("(167.,166.,166.)", "(1.,0.,0.)"),
            ("(166.,167.,166.)", "(0.,1.,0.)"),
        ):
            assert fine.count(old) == 1
            fine = fine.replace(old, new)
        with temporary("look-assembly-trim-") as directory:
            for label, model in (("assembly-scale", coarse), ("part-scale", fine)):
                source = Path(directory) / f"{label}.step"
                source.write_text(model, encoding="utf-8")
                code, log, timed_out = run([executable, "inspect", source, "--json"], 10)
                record(f"{name}-{label}", log)
                actual = [(d["source_face_id"], d.get("terminal_reason")) for d in diagnostics(log)]
                ok = code == 0 and not timed_out and not actual
                print(name, label, "both faces survive" if ok else "UNEXPECTED")
                failed |= not ok
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
