#!/usr/bin/env python3
"""Assembles one step's result folder for the current commit. It records what it
is given and decides nothing: `./bolt verify` judges the result."""

import argparse
import hashlib
import json
import platform
import sys
import xml.etree.ElementTree as ElementTree
from pathlib import Path

import verify


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--step", required=True)
    parser.add_argument("--decision", choices=["PASS", "FAIL", "BLOCKED"], required=True)
    parser.add_argument("--performance", choices=["isolated", "shared"], required=True)
    parser.add_argument("--tests", type=Path, nargs="+", required=True, help="JUnit files")
    parser.add_argument("--metrics", type=Path, nargs="+", required=True)
    parser.add_argument("--review", type=Path, required=True)
    args = parser.parse_args()
    root = Path(verify.git("rev-parse", "--show-toplevel").decode().strip())
    if verify.git("status", "--porcelain").strip():
        print("[ERROR] commit or remove local changes first", file=sys.stderr)
        return 1
    digest = verify.input_digest("HEAD")
    for path in [*args.tests, *args.metrics]:
        stamp = Path(f"{path}.digest")
        expected = f"{digest} {hashlib.sha256(path.read_bytes()).hexdigest()}"
        if not stamp.exists() or stamp.read_text().strip() != expected:
            print(f"[ERROR] {path} was not produced by these inputs; run it again", file=sys.stderr)
            return 1
    commit = verify.git("rev-parse", "HEAD").decode().strip()

    suites = ElementTree.Element("testsuites")
    for path in args.tests:
        suites.extend(ElementTree.parse(path).getroot().iter("testsuite"))
    metrics: dict = {}
    raw = {f"raw-{path.name}": path.read_bytes() for path in args.metrics}
    if len(raw) != len(args.metrics):
        print("[ERROR] metrics files need different names", file=sys.stderr)
        return 1
    for data in raw.values():
        for name, value in json.loads(data)["metrics"].items():
            if name in metrics:
                print(f"[ERROR] metric given twice: {name}", file=sys.stderr)
                return 1
            metrics[name] = value
    files = {
        "tests.xml": ElementTree.tostring(suites, encoding="utf-8"),
        "metrics.json": (json.dumps({"metrics": metrics}, indent=2) + "\n").encode(),
        "review.md": args.review.read_bytes(),
    } | raw
    manifest = {
        "step": args.step,
        "decision": args.decision,
        "commit": commit,
        "input_digest": digest,
        "performance": args.performance,
        "machine": platform.platform(),
        "files": {name: hashlib.sha256(data).hexdigest() for name, data in files.items()},
    }
    folder = root / "verification" / args.step / "results" / commit
    folder.mkdir(parents=True)
    for name, data in files.items():
        (folder / name).write_bytes(data)
    (folder / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(folder.relative_to(root))
    return 0


if __name__ == "__main__":
    sys.exit(main())
