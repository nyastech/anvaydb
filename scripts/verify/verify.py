#!/usr/bin/env python3
"""Merge gate for verification evidence. Reads Git objects only and never runs
code from the revision it checks. See verification/README.md."""

import argparse
import fnmatch
import hashlib
import json
import math
import re
import subprocess
import sys
import tomllib
import xml.etree.ElementTree as ElementTree

COMMIT = re.compile(r"[0-9a-f]{40}")
RESULTS = re.compile(r"^verification/[^/]+/results/")
REQUIRED = {"tests.xml", "metrics.json", "review.md"}


class GateError(Exception):
    pass


def git(*args: str, data: bytes | None = None) -> bytes:
    done = subprocess.run(["git", *args], input=data, capture_output=True, check=False)
    if done.returncode != 0:
        raise GateError(f"git {args[0]} failed: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def tree(ref: str) -> dict[str, tuple[str, str]]:
    """Maps each tracked path to its mode and object id."""
    files = {}
    for entry in git("ls-tree", "-r", "-z", "--full-tree", ref).split(b"\0"):
        if entry:
            meta, path = entry.split(b"\t", 1)
            mode, _kind, oid = meta.decode().split()
            files[path.decode("utf-8", "surrogateescape")] = (mode, oid)
    return files


def show(ref: str, path: str) -> bytes:
    return git("cat-file", "blob", f"{ref}:{path}")


def input_digest(ref: str) -> str:
    """SHA-256 over the path, mode and content of every non-result file."""
    digest = hashlib.sha256()
    for path, (mode, oid) in sorted(tree(ref).items()):
        if RESULTS.match(path):
            continue
        content = oid.encode() if mode == "160000" else git("cat-file", "blob", oid)
        name = path.encode("utf-8", "surrogateescape")
        for part in (name, mode.encode(), hashlib.sha256(content).digest()):
            digest.update(len(part).to_bytes(8, "big") + part)
    return digest.hexdigest()


def load_steps(ref: str) -> tuple[int, dict[str, int]]:
    data = tomllib.loads(show(ref, "verification/steps.toml").decode())
    return data["current_phase"], {step["id"]: step["phase"] for step in data["step"]}


def check_history(base: str, head: str) -> list[str]:
    """Evidence is append-only, and steps cannot be dropped or postponed."""
    errors = []
    if git("merge-base", base, head).strip() != git("rev-parse", f"{base}^{{commit}}").strip():
        errors.append("head is not up to date with base")
    old, new = tree(base), tree(head)
    for path in old:
        if RESULTS.match(path) and new.get(path) != old[path]:
            errors.append(f"published evidence changed or removed: {path}")
    for path in new.keys() - old.keys():
        if RESULTS.match(path) and "/".join(path.split("/")[:4]) + "/manifest.json" in old:
            errors.append(f"file added to published evidence: {path}")
    if "verification/steps.toml" in old:
        old_phase, old_steps = load_steps(base)
        new_phase, new_steps = load_steps(head)
        if new_phase < old_phase:
            errors.append("current_phase moved backwards")
        for step, phase in old_steps.items():
            if step not in new_steps or new_steps[step] > phase:
                errors.append(f"step removed or postponed: {step}")
    return errors


def covered_cases(step: str, junit: bytes) -> set[str]:
    """Case ids of passing tests. Raises GateError if any test failed."""
    if b"<!" in junit.replace(b"<![CDATA[", b""):
        raise GateError("tests.xml may not declare a document type or entities")
    cases, failed = set(), []
    for case in ElementTree.fromstring(junit).iter("testcase"):
        name = case.get("name", "")
        if case.find("failure") is not None or case.find("error") is not None:
            failed.append(name)
        elif case.find("skipped") is None:
            for group in re.findall(rf"{step.lower()}((?:_\d\d)+)(?!\d)", name.lower()):
                cases.update(f"{step}-{number}" for number in group.strip("_").split("_"))
    if failed:
        raise GateError(f"failed tests: {', '.join(failed)}")
    return cases


def check_outcomes(ref: str, step: str, folder: str) -> list[str]:
    """The artifacts must show every case passing and every limit met."""
    try:
        required = set(re.findall(rf"\b{step}-\d\d\b", show(ref, f"verification/{step}/cases.md").decode()))
        gates = tomllib.loads(show(ref, f"verification/{step}/workload.toml").decode())["gate"]
        covered = covered_cases(step, show(ref, f"{folder}/tests.xml"))
        metrics = json.loads(show(ref, f"{folder}/metrics.json"))["metrics"]
        review = show(ref, f"{folder}/review.md").decode()
    except (GateError, ElementTree.ParseError, ValueError, KeyError, TypeError) as error:
        return [f"unusable artifacts: {error}"]
    errors = []
    if not required or not gates:
        errors.append("step defines no cases or no limits")
    if missing := required - covered:
        errors.append(f"cases without a passing test: {', '.join(sorted(missing))}")
    for gate in gates:
        value = metrics.get(gate["metric"])
        number = isinstance(value, (int, float)) and not isinstance(value, bool)
        low, high = gate.get("min", float("-inf")), gate.get("max", float("inf"))
        if not number or not math.isfinite(value) or not low <= value <= high:
            errors.append(f"limit not met: {gate['metric']} is {value}")
    if "Decision: PASS" not in review.splitlines():
        errors.append("review.md has no PASS decision")
    return errors


def inputs(ref: str) -> dict[str, tuple[str, str]]:
    return {path: entry for path, entry in tree(ref).items() if not RESULTS.match(path)}


def check_tested_commit(
    ref: str, tested: str, recorded: str, merged: bool, current: bool
) -> list[str]:
    """The tested commit must be in this history with the recorded inputs."""
    if not isinstance(tested, str) or not COMMIT.fullmatch(tested):
        return ["tested commit is not a full commit id"]
    try:
        git("merge-base", "--is-ancestor", tested, ref)
    except GateError:
        # A squash merge drops the branch commits. The pull request gate checked
        # them, and the digest still ties the evidence to this tree.
        return [] if merged else ["tested commit is not part of this branch"]
    if input_digest(tested) != recorded:
        return ["tested commit has different inputs from the evidence"]
    expected = inputs(tested)
    if current and any(
        inputs(commit) != expected
        for commit in git("rev-list", f"{tested}..{ref}").decode().split()
    ):
        return ["a commit after the tested one changed more than evidence"]
    return []


def check_result(ref: str, folder: str, files: dict, digest: str | None, merged: bool) -> list[str]:
    """Returns the reasons one result folder is not valid PASS evidence."""
    try:
        manifest = json.loads(show(ref, f"{folder}/manifest.json"))
        decision, tested = manifest["decision"], manifest["commit"]
        checksums, recorded = manifest["files"], manifest["input_digest"]
        performance = manifest["performance"]
    except (GateError, ValueError, KeyError, TypeError):
        return ["manifest is missing or malformed"]
    errors = []
    if decision != "PASS":
        errors.append(f"decision is {decision}")
    if digest is not None and recorded != digest:
        errors.append("evidence is for different inputs")
    errors += check_tested_commit(ref, tested, recorded, merged, digest is not None)
    if folder.rsplit("/", 1)[1] != tested:
        errors.append("folder does not match the tested commit")
    if performance != "isolated":
        errors.append("performance was not measured on an isolated runner")
    if missing := REQUIRED - set(checksums):
        errors.append(f"missing artifacts: {', '.join(sorted(missing))}")
    present = {path[len(folder) + 1 :] for path in files if path.startswith(f"{folder}/")}
    if present != set(checksums) | {"manifest.json"}:
        errors.append("files do not match the manifest")
    for name in present & set(checksums):
        if hashlib.sha256(show(ref, f"{folder}/{name}")).hexdigest() != checksums[name]:
            errors.append(f"checksum mismatch: {name}")
    return errors or check_outcomes(ref, folder.split("/")[1], folder)


def check_new_results(ref: str, files: dict, published: dict) -> list[str]:
    """Everything published later counts as checked, so nothing unchecked may
    get in, even beside a valid result. Recorded failures are welcome."""
    errors = []
    folders = {"/".join(path.split("/")[:4]) for path in files if RESULTS.match(path)}
    for folder in sorted(folders):
        if f"{folder}/manifest.json" in published:
            continue
        try:
            failed = json.loads(show(ref, f"{folder}/manifest.json"))["decision"] in {"FAIL", "BLOCKED"}
        except (GateError, ValueError, KeyError, TypeError):
            failed = False
        if not failed and (reasons := check_result(ref, folder, files, None, False)):
            errors.append(f"invalid new evidence in {folder}: {', '.join(reasons)}")
    return errors


def check_evidence(ref: str, base: str | None = None, merged: bool = False) -> list[str]:
    files, errors = tree(ref), []
    published = tree(base) if base else {}
    for path, (mode, _oid) in files.items():
        if RESULTS.match(path) and mode != "100644":
            errors.append(f"evidence must be a regular, non-executable file: {path}")
    if not merged:
        errors += check_new_results(ref, files, published)
    current, steps = load_steps(ref)
    digest = input_digest(ref)
    for step, phase in steps.items():
        if phase > current:
            continue
        prefix = f"verification/{step}/results/"
        folders = sorted({
            prefix + path[len(prefix) :].split("/", 1)[0]
            for path in files
            if path.startswith(prefix)
        })
        wanted = digest if phase == current else None
        # Squash merges drop tested commits, so only evidence that already passed
        # the gate on the base branch may name a commit that is gone.
        reasons = {
            folder: check_result(
                ref, folder, files, wanted, merged or f"{folder}/manifest.json" in published
            )
            for folder in folders
        }
        if not folders:
            errors.append(f"{step}: BLOCKED, no evidence")
        elif all(reasons.values()):
            detail = "; ".join(f"{f.rsplit('/', 1)[1][:12]}: {', '.join(r)}" for f, r in reasons.items())
            errors.append(f"{step}: BLOCKED, {detail}")
    return errors


def sensitive_changes(base: str, head: str) -> list[str]:
    """Changed paths matching the base branch's own list."""
    old, new = tree(base), tree(head)
    changed = {path for path in old.keys() | new.keys() if old.get(path) != new.get(path)}
    if ".github/sensitive-paths" not in old:
        return sorted(changed)
    lines = show(base, ".github/sensitive-paths").decode().splitlines()
    patterns = [line for line in lines if line and not line.startswith("#")]
    return sorted(p for p in changed if any(fnmatch.fnmatchcase(p, pat) for pat in patterns))


def check_approval(
    changed: list[str], reviews: list, permissions: dict, author: str, head: str
) -> list[str]:
    """A writer other than the author must have approved exactly this head."""
    latest = {}
    for review in reviews:
        if review["state"] in {"APPROVED", "CHANGES_REQUESTED", "DISMISSED"}:
            latest[review["user"]["login"]] = review
    approved = any(
        review["state"] == "APPROVED"
        and review["commit_id"] == head
        and login != author
        and review["user"]["type"] == "User"
        and permissions.get(login) in {"admin", "write"}
        for login, review in latest.items()
    )
    if not changed or approved:
        return []
    return [f"independent approval of the latest commit is required for: {', '.join(changed)}"]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("digest").add_argument("--ref", default="HEAD")
    evidence = commands.add_parser("evidence")
    evidence.add_argument("--ref", default="HEAD")
    evidence.add_argument("--base", help="branch whose evidence already passed the gate")
    evidence.add_argument("--merged", action="store_true", help="ref is a squash merge on main")
    gate = commands.add_parser("gate")
    gate.add_argument("--base", required=True)
    gate.add_argument("--head", required=True)
    gate.add_argument("--author", required=True)
    gate.add_argument("--reviews", required=True, help="JSON file from the reviews API")
    gate.add_argument("--permissions", required=True, help="JSON map of login to permission")
    args = parser.parse_args()
    try:
        if args.command == "digest":
            print(input_digest(args.ref))
            return 0
        if args.command == "evidence":
            errors = check_evidence(args.ref, args.base, args.merged)
        else:
            head = git("rev-parse", f"{args.head}^{{commit}}").decode().strip()
            with open(args.reviews, encoding="utf-8") as handle:
                reviews = json.load(handle)
            with open(args.permissions, encoding="utf-8") as handle:
                permissions = json.load(handle)
            changed = sensitive_changes(args.base, head)
            errors = check_history(args.base, head) + check_evidence(head, args.base)
            errors += check_approval(changed, reviews, permissions, args.author, head)
    except (GateError, KeyError, ValueError) as error:
        errors = [f"cannot verify: {error}"]
    for error in errors:
        print(f"[ERROR] {error}", file=sys.stderr)
    print("[OK] Verification gate passed" if not errors else "[BLOCKED] Verification gate")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
