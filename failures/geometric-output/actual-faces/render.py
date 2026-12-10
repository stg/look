"""Render the reduced visual cases with the native Look CLI."""
import argparse
from pathlib import Path
import shutil
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[1]))
from support import output_dir, record, run, temporary

CASES = ["03", "04-streak", "05-streak", "06", "06-control", "07", "07-control",
         "08", "09", "10"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--look-exe", type=Path, required=True)
    parser.add_argument("--case", action="append", choices=CASES)
    parser.add_argument("--timeout", type=float, default=10)
    parser.add_argument("--no-edges", action="store_true")
    args = parser.parse_args()
    if not 0 < args.timeout <= 10:
        parser.error("timeout must be in (0, 10]")
    executable = args.look_exe.resolve(strict=True)
    failed = False
    for name in args.case or CASES:
        fixture = HERE / f"case-{name}.stepdata"
        with temporary("look-render-") as directory:
            source = Path(directory) / "case.step"
            shutil.copyfile(fixture, source)
            tag = "case-" + name + ("-no-edges" if args.no_edges else "")
            destination = output_dir() / (tag + ".png")
            destination.unlink(missing_ok=True)
            command = [executable, "render", source, "--view", "iso", "--camera", "orthographic",
                       "--resolution", "512x512", "--up-axis", "z", "--material-mode", "source",
                       "--ambient", "0.18", "--light-intensity", "1.2", "--background", "#ffffff00",
                       "--antialias", "--ambient-occlusion", "--output", destination]
            if not args.no_edges:
                command.append("--edges")
            code, log, timed_out = run(command, args.timeout)
            record(tag, log)
            ok = code == 0 and not timed_out and destination.is_file()
            print(tag, "rendered" if ok else "FAILED", flush=True)
            failed |= not ok
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
