#!/usr/bin/env python3
"""V01a-01: build and start AnvayDB from clean clones, using only the
documented commands. Writes JUnit and metrics for the evidence record.

--dependency-cache reuses compiled dependencies for development runs. Leave it
out for acceptance, where every install builds everything."""

import argparse
import json
import os
import secrets
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path
from xml.sax.saxutils import quoteattr

IDLE_SECONDS = 30


def install(clone: Path, cache: str | None) -> Path:
    root = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip()
    subprocess.run(["git", "clone", "-q", "--no-local", root, str(clone)], check=True)
    env = {k: v for k, v in os.environ.items() if not k.endswith("_API_KEY")}
    if cache:
        env["CARGO_TARGET_DIR"] = str(Path(cache).resolve())
    subprocess.run(["cargo", "fetch", "-q", "--locked"], cwd=clone, env=env, check=True)
    build = ["cargo", "build", "-q", "--release", "--locked", "--offline"]
    subprocess.run(build, cwd=clone, env=env, check=True)
    return Path(env.get("CARGO_TARGET_DIR", clone / "target")) / "release/anvaydb"


def start(binary: Path, data: Path) -> tuple[subprocess.Popen, float]:
    """Starts a server and returns it with the milliseconds until it was ready."""
    env = os.environ | {"ANVAY_DEMO_TOKEN": secrets.token_hex(32)}
    command = [binary, "serve", "--data-dir", data, "--profile", "demo", "--listen", "127.0.0.1:0"]
    began = time.monotonic()
    server = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, text=True)
    base = server.stdout.readline().strip().removeprefix("listening on ")
    try:
        with urllib.request.urlopen(f"{base}/v1/admin/ready", timeout=10) as response:
            response.read()
    except (OSError, ValueError):
        server.kill()
        raise
    return server, (time.monotonic() - began) * 1000


def rss_mib(server: subprocess.Popen) -> float:
    for line in Path(f"/proc/{server.pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) / 1024
    raise ValueError("no VmRSS")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--dependency-cache")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    startups, servers, failures = [], [], []
    with tempfile.TemporaryDirectory() as folder:
        try:
            for run in range(args.runs):
                try:
                    binary = install(Path(folder) / f"clone-{run}", args.dependency_cache)
                    server, startup = start(binary, Path(folder) / f"data-{run}")
                    servers.append(server)
                    startups.append(startup)
                except (subprocess.CalledProcessError, OSError, ValueError) as error:
                    failures.append(f"run {run}: {error}")
            time.sleep(IDLE_SECONDS)
            memory = [rss_mib(server) for server in servers if server.poll() is None]
        finally:
            for server in servers:
                server.kill()
                server.wait()
    if len(memory) != args.runs:
        failures.append(f"{len(memory)} of {args.runs} servers were still running")
    metrics = {"clean_install_failures": len(failures), "clean_install_runs": args.runs}
    if startups and memory:
        metrics |= {"startup_ms": max(startups), "idle_rss_mib": max(memory)}
    (args.output / "metrics.json").write_text(json.dumps({"metrics": metrics}, indent=2) + "\n")
    detail = f"<failure message={quoteattr('; '.join(failures))}/>" if failures else ""
    case = f'<testcase name="v01a_01_clean_installs">{detail}</testcase>'
    (args.output / "tests.xml").write_text(f"<testsuites><testsuite>{case}</testsuite></testsuites>\n")
    print(json.dumps(metrics), *failures, sep="\n")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
