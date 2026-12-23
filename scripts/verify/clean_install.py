#!/usr/bin/env python3
"""V01a-01: build and start AnvayDB from clean clones, using only the
documented commands. Writes JUnit and metrics for the evidence record.

--dependency-cache reuses compiled dependencies for development runs. Leave it
out for acceptance, where every install builds everything."""

import argparse
import http.client
import json
import os
import secrets
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path
from xml.sax.saxutils import quoteattr

IDLE_SECONDS = 30
# Far above the acceptance limit, so a slow start is still measured.
STARTUP_SECONDS = 60


def clean_environment() -> dict[str, str]:
    """Without model credentials, which nothing here may need, or wrappers such
    as sccache, which would reuse compiled code without saying so."""
    ignored = ("_API_KEY", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")
    return {k: v for k, v in os.environ.items() if not k.endswith(ignored)}


def install(clone: Path, cache: str | None) -> Path:
    root = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip()
    subprocess.run(["git", "clone", "-q", "--no-local", root, str(clone)], check=True)
    env = clean_environment()
    # Explicit, so a shared target folder on this machine is never picked up.
    target = Path(cache).resolve() if cache else clone / "target"
    subprocess.run(["cargo", "fetch", "-q", "--locked"], cwd=clone, env=env, check=True)
    build = ["cargo", "build", "-q", "--release", "--locked", "--offline", "--target-dir", target]
    subprocess.run(build, cwd=clone, env=env, check=True)
    return target / "release/anvaydb"


def start(binary: Path, data: Path) -> tuple[subprocess.Popen, float]:
    """Starts a server and returns it with the milliseconds until it was ready."""
    env = clean_environment() | {"ANVAY_DEMO_TOKEN": secrets.token_hex(32)}
    command = [binary, "serve", "--data-dir", data, "--profile", "demo", "--listen", "127.0.0.1:0"]
    began = time.monotonic()
    server = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, text=True)
    # Killing a hung server ends both the wait for its address and the request.
    deadline = threading.Timer(STARTUP_SECONDS, server.kill)
    deadline.start()
    try:
        base = server.stdout.readline().strip().removeprefix("listening on ")
        with urllib.request.urlopen(f"{base}/v1/admin/ready") as response:
            response.read()
    except (OSError, ValueError, http.client.HTTPException) as error:
        server.kill()
        server.wait()
        raise ValueError(f"server did not become ready: {error}") from error
    finally:
        deadline.cancel()
    return server, (time.monotonic() - began) * 1000


def stop(server: subprocess.Popen) -> None:
    server.terminate()
    if server.wait(timeout=30) != 0:
        raise ValueError(f"server exited with {server.returncode}")


def install_and_restart(
    run: int, folder: Path, cache: str | None
) -> tuple[subprocess.Popen, float, int]:
    """Returns the restarted server, its slower startup time and its binary's size."""
    binary, data = install(folder / f"clone-{run}", cache), folder / f"data-{run}"
    server, first = start(binary, data)
    try:
        identity = json.loads((data / "FORMAT").read_text())["store_id"]
        stop(server)
    finally:
        server.kill()
    server, second = start(binary, data)
    if json.loads((data / "FORMAT").read_text())["store_id"] != identity:
        server.kill()
        raise ValueError("store identity changed across a restart")
    return server, max(first, second), binary.stat().st_size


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
    # Absolute, because Cargo runs in another folder.
    args.output = args.output.resolve()
    startups, memory, sizes, failures = [], [], [], []
    kind = subprocess.check_output(["stat", "-f", "-c", "%T", args.output], text=True).strip()
    if kind in {"tmpfs", "ramfs"}:
        parser.error("--output must be on a real disk; clones and stores go there too")
    with tempfile.TemporaryDirectory(dir=args.output) as folder:
        for run in range(args.runs):
            try:
                server, startup, size = install_and_restart(
                    run, Path(folder), args.dependency_cache
                )
                try:
                    # Measured alone, before the next build can disturb it.
                    time.sleep(IDLE_SECONDS)
                    memory.append(rss_mib(server))
                    startups.append(startup)
                    sizes.append(size)
                    stop(server)
                finally:
                    server.kill()
                    server.wait()
            except (subprocess.SubprocessError, OSError, ValueError, KeyError) as error:
                failures.append(f"run {run}: {error}")
    metrics = {
        "clean_install_failures": len(failures),
        "clean_install_runs": args.runs,
        "restarts": len(startups),
        "reused_compiled_dependencies": int(args.dependency_cache is not None),
    }
    if startups and memory:
        metrics |= {
            "startup_ms": max(startups),
            "idle_rss_mib": max(memory),
            "binary_bytes": max(sizes),
        }
    (args.output / "metrics.json").write_text(json.dumps({"metrics": metrics}, indent=2) + "\n")
    detail = f"<failure message={quoteattr('; '.join(failures))}/>" if failures else ""
    case = f'<testcase name="v01a_01_clean_installs">{detail}</testcase>'
    (args.output / "tests.xml").write_text(f"<testsuites><testsuite>{case}</testsuite></testsuites>\n")
    print(json.dumps(metrics), *failures, sep="\n")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
