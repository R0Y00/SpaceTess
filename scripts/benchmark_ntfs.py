"""Run elevated, rotating whole-volume CLI benchmarks. Emit aggregate JSON lines."""
import argparse
import csv
import ctypes
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile
import time


def measure(tool, exe, drive, work):
    if tool == "wiztree":
        output = work / "root.csv"
        output.unlink(missing_ok=True)
        args = [exe, drive, f"/export={output}", "/admin=1", "/exportfolders=1",
                "/exportfiles=0", "/exportmaxdepth=1", "/exportmftrecno=1"]
    else:
        backend = "volume" if tool == "baseline" else "auto"
        args = [exe, "scan", drive + "\\", "--backend", backend]
    started = time.perf_counter()
    result = subprocess.run(args, stdout=subprocess.PIPE, check=True)
    elapsed = time.perf_counter() - started

    if tool == "wiztree":
        with output.open(encoding="utf-8-sig", newline="") as stream:
            rows = csv.reader(stream)
            for header in rows:
                if "MFTRECNO" in header:
                    break
            else:
                raise ValueError("Missing WizTree CSV header")
            root = next(row for row in rows if row[0].upper() == drive + "\\")
            if int(root[header.index("MFTRECNO")]) != 5:
                raise ValueError("Expected NTFS root MFT record 5")
        summary = dict(files=int(root[5]), directories=int(root[6]), logical=int(root[1]),
                       allocated=int(root[2]))
    else:
        report = json.loads(result.stdout)
        if report["backend"] not in ("ntfs-layout", "ntfs-mft") or report["usage"]["errors"]:
            raise ValueError("Expected a successful NTFS volume scan")
        usage = report["usage"]
        summary = dict(backend=report["backend"], files=usage["files"], directories=report["directories"],
                       logical=usage["logical_bytes"], allocated=usage["allocated_bytes"],
                       workers=report.get("workers", 1), scan_s=round(report["elapsed_ms"] / 1000, 3))
    return dict(tool=tool, wall_s=round(elapsed, 3), **summary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("drive", help="Local NTFS drive, e.g. D:")
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--wiztree", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if os.name != "nt" or not ctypes.windll.shell32.IsUserAnAdmin():
        parser.error("Run in an elevated Windows terminal")
    drive = args.drive.rstrip("\\").upper()
    if not re.fullmatch("[A-Z]:", drive) or args.rounds < 1:
        parser.error("Expected a drive letter and a positive number of rounds")
    tools = [(name, getattr(args, name).resolve(strict=True))
             for name in ("baseline", "candidate", "wiztree")]
    results = {name: [] for name, _ in tools}
    with tempfile.TemporaryDirectory(prefix="spacetess-bench-") as directory:
        for n in range(args.rounds + 1):
            shift = max(n - 1, 0) % len(tools)
            for name, exe in tools[shift:] + tools[:shift]:
                row = measure(name, exe, drive, Path(directory))
                print(json.dumps(dict(round=n, warmup=n == 0, **row)), flush=True)
                if n:
                    results[name].append(row["wall_s"])
    print(json.dumps({"median_wall_s": {k: statistics.median(v) for k, v in results.items()}}))


if __name__ == "__main__":
    main()
