#!/usr/bin/env python3
"""V01a-01: build and start AnvayDB from clean clones, using only the
documented commands. Writes JUnit and metrics for the evidence record.

--dependency-cache reuses compiled dependencies for development runs. Leave it
out for acceptance, where every install builds everything.

Dependencies are downloaded first. Everything after that runs in a sandbox whose
only network is loopback and where the original checkout is hidden, so nothing can
quietly depend on another machine or on files that are not in the clone."""

import argparse
import http.client
import json
import os
import secrets
import shutil
import socket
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
SCRIPT = Path(__file__).resolve()
CHECKOUT = SCRIPT.parents[2]


def clean_environment() -> dict[str, str]:
    """Without model credentials, which nothing here may need, or wrappers such
    as sccache, which would reuse compiled code without saying so."""
    env = {k: v for k, v in os.environ.items() if not k.endswith("_API_KEY")}
    # Empty rather than unset: that also turns off wrappers in Cargo's config files.
    return env | {"RUSTC_WRAPPER": "", "RUSTC_WORKSPACE_WRAPPER": ""}


def fetch(clone: Path) -> None:
    root = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip()
    subprocess.run(["git", "clone", "-q", "--no-local", root, str(clone)], check=True)
    command = ["cargo", "fetch", "-q", "--locked"]
    subprocess.run(command, cwd=clone, env=clean_environment(), check=True)


def install(clone: Path, cache: str | None) -> Path:
    env = clean_environment()
    # Explicit, so a shared target folder on this machine is never picked up.
    target = Path(cache).resolve() if cache else clone / "target"
    # Cargo can keep intermediate files elsewhere, so that is set as well.
    env["CARGO_BUILD_BUILD_DIR"] = str(target)
    build = ["cargo", "build", "-q", "--release", "--locked", "--offline", "--target-dir", target]
    subprocess.run(build, cwd=clone, env=env, check=True)
    return target / "release/anvaydb"


def start(binary: Path, data: Path, clone: Path) -> tuple[subprocess.Popen, float]:
    """Starts a server and returns it with the milliseconds until it was ready.
    It runs in the clone, so it cannot find files from the original checkout."""
    env = clean_environment() | {"ANVAY_DEMO_TOKEN": secrets.token_hex(32)}
    command = [binary, "serve", "--data-dir", data, "--profile", "demo", "--listen", "127.0.0.1:0"]
    began = time.monotonic()
    server = subprocess.Popen(command, cwd=clone, env=env, stdout=subprocess.PIPE, text=True)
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
    clone: Path, data: Path, cache: str | None, record: dict
) -> subprocess.Popen:
    """Returns the restarted server, and adds both startup times and the size of
    its binary to the record."""
    binary = install(clone, cache)
    record["binary_bytes"] = binary.stat().st_size
    server, record["startup_ms"] = start(binary, data, clone)
    try:
        identity = json.loads((data / "FORMAT").read_text())["store_id"]
        stop(server)
    finally:
        server.kill()
    server, record["restart_ms"] = start(binary, data, clone)
    if json.loads((data / "FORMAT").read_text())["store_id"] != identity:
        server.kill()
        raise ValueError("store identity changed across a restart")
    return server


def rss_mib(server: subprocess.Popen) -> float:
    for line in Path(f"/proc/{server.pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) / 1024
    raise ValueError("no VmRSS")


def measure(folder: Path, cache: str | None) -> dict:
    """Builds and runs one fetched clone. Called inside the sandbox."""
    # Recorded, so the gate can tell that the sandbox really had no network.
    record = {"networks": sorted(name for _, name in socket.if_nameindex())}
    try:
        server = install_and_restart(folder / "clone", folder / "data", cache, record)
        try:
            # Measured alone, before the next build can disturb it.
            time.sleep(IDLE_SECONDS)
            record["idle_rss_mib"] = rss_mib(server)
            stop(server)
        finally:
            server.kill()
            server.wait()
    except (subprocess.SubprocessError, OSError, ValueError, KeyError) as error:
        record["error"] = str(error)
    return record


def sandbox(*visible: Path) -> list:
    """A command prefix: the same user and files, but no network except its own
    loopback, and nothing from the original checkout except `visible`."""
    command = ["bwrap", "--unshare-net", "--die-with-parent", "--dev-bind", "/", "/"]
    command += ["--tmpfs", CHECKOUT, "--ro-bind", SCRIPT, SCRIPT]
    for path in visible:
        command += ["--bind", path, path]
    return [*command, "--chdir", visible[0], "--"]


def clean_install(folder: Path, cache: str | None) -> dict:
    """Downloads with the network, then does the rest without it."""
    folder.mkdir()
    caches = [Path(cache).resolve()] if cache else []
    command = [*sandbox(folder, *caches), sys.executable, SCRIPT, "--offline-part", folder]
    command += ["--output", folder]
    if cache:
        command += ["--dependency-cache", *caches]
    try:
        fetch(folder / "clone")
        subprocess.run(command, check=True)
        return json.loads((folder / "record.json").read_text())
    except (subprocess.SubprocessError, OSError, ValueError) as error:
        return {"error": str(error)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--dependency-cache")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--offline-part", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.offline_part:
        record = measure(args.offline_part, args.dependency_cache)
        (args.offline_part / "record.json").write_text(json.dumps(record))
        return 0
    if not shutil.which("bwrap"):
        parser.error("install bubblewrap (bwrap), which cuts the network off")
    args.output.mkdir(parents=True, exist_ok=True)
    # Absolute, because Cargo runs in another folder.
    args.output = args.output.resolve()
    installs, failures = [], []
    kind = subprocess.check_output(["stat", "-f", "-c", "%T", args.output], text=True).strip()
    if kind in {"tmpfs", "ramfs"}:
        parser.error("--output must be on a real disk; clones and stores go there too")
    with tempfile.TemporaryDirectory(dir=args.output) as folder:
        for run in range(args.runs):
            install_folder = Path(folder) / f"install-{run}"
            record = {"run": run, "error": None}
            record |= clean_install(install_folder, args.dependency_cache)
            installs.append(record)
            if record["error"] is not None:
                failures.append(f"run {run}: {record['error']}")
    worked = [record for record in installs if record["error"] is None]
    metrics = {
        "clean_install_failures": len(failures),
        "clean_install_runs": args.runs,
        "restarts": len(worked),
        "reused_compiled_dependencies": int(args.dependency_cache is not None),
    }
    if worked:
        metrics |= {
            "startup_ms": max(max(r["startup_ms"], r["restart_ms"]) for r in worked),
            "idle_rss_mib": max(r["idle_rss_mib"] for r in worked),
            "binary_bytes": max(r["binary_bytes"] for r in worked),
        }
    report = {"metrics": metrics, "installs": installs}
    (args.output / "metrics.json").write_text(json.dumps(report, indent=2) + "\n")
    detail = f"<failure message={quoteattr('; '.join(failures))}/>" if failures else ""
    case = f'<testcase name="v01a_01_clean_installs">{detail}</testcase>'
    (args.output / "tests.xml").write_text(f"<testsuites><testsuite>{case}</testsuite></testsuites>\n")
    print(json.dumps(metrics), *failures, sep="\n")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
