#!/usr/bin/env python3
"""Merge gate for verification evidence. Reads Git objects only and never runs
code from the revision it checks. See verification/README.md."""

import argparse
import fnmatch
import hashlib
import json
import math
import re
import statistics
import subprocess
import sys
import tomllib
import xml.etree.ElementTree as ElementTree

COMMIT = re.compile(r"[0-9a-f]{40}")
RESULTS = re.compile(r"^verification/[^/]+/results/")
REQUIRED = {"tests.xml", "metrics.json", "review.md"}
RAW_REPORT = re.compile(r"raw-.+\.json")


MEASURED = (
    "p50_ms",
    "p95_ms",
    "p99_ms",
    "attempts_per_second",
    "logical_events_per_second",
    "wal_bytes",
    "peak_rss_kib",
)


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
    current, steps = data["current_phase"], {step["id"]: step["phase"] for step in data["step"]}
    if len(steps) != len(data["step"]) or not all(map(is_count, [current, *steps.values()])):
        raise GateError("steps.toml needs unique step ids and positive whole phases")
    return current, steps


def check_history(base: str, head: str) -> list[str]:
    """Evidence is append-only, and steps cannot be dropped or moved."""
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
        if new_phase > old_phase + 1:
            errors.append("current_phase may advance by only one")
        if new_phase > old_phase:
            # Later work changes the inputs, so the closing phase is judged on
            # what was accepted: the base branch.
            open_steps = check_evidence(base, merged=True)
            errors += [f"phase {old_phase} is not closed: {error}" for error in open_steps]
        for step, phase in old_steps.items():
            if new_steps.get(step) != phase:
                errors.append(f"step removed or moved to another phase: {step}")
        for step in new_steps.keys() - old_steps.keys():
            # Steps of closed phases may use old evidence, so none can be added.
            if new_steps[step] < new_phase:
                errors.append(f"new step in a closed phase: {step}")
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


def is_count(value: object) -> bool:
    return type(value) is int and value > 0


def is_time(value: object) -> bool:
    return type(value) in (int, float) and math.isfinite(value) and value > 0


def check_sweep(workload: dict, results: list, metrics: dict) -> list[str]:
    """Every run of every variant must be there and support the summary."""
    reference, runs = workload["reference"], range(workload["runs"])
    requests, warmup = workload["requests_per_variant"], workload["warmup_requests"]
    paced = (reference["clients"], reference["writes_per_second"], 0)
    variants = [paced] + [
        (clients, 0, round(ratio * 100))
        for clients in workload["clients"]
        for ratio in workload["duplicate_ratios"]
    ]
    found, errors = {}, []
    for result in results:
        variant = result["variant"]
        key = (variant["clients"], variant["writes_per_second"], variant["duplicate_percent"])
        found.setdefault((key, result["run"]), []).append(result)
        minimum = reference["minimum_requests"] if key == paced else requests
        if not is_count(variant["requests"]) or not is_count(variant["warmup"]):
            return [*errors, f"request counts must be whole numbers for variant {key}"]
        if variant["requests"] < minimum or variant["warmup"] < warmup:
            errors.append(f"too few requests for variant {key}")
        for name in MEASURED:
            value = result[name]
            # WAL bytes are null when the log rotated, which is inconclusive.
            if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
                errors.append(f"unusable {name} for variant {key}")
        if not errors:
            unique = result["attempts_per_second"] * (1 - key[2] / 100)
            ordered = result["p50_ms"] <= result["p95_ms"] <= result["p99_ms"]
            if not ordered or not math.isclose(
                result["logical_events_per_second"], unique, rel_tol=0.01
            ):
                errors.append(f"contradictory measurements for variant {key}")
            # Request n of a paced run is never sent before (n - 1) / rate seconds.
            count, rate = variant["requests"], key[1]
            if rate and result["attempts_per_second"] * (count - 1) > rate * count:
                errors.append(f"faster than the paced load for variant {key}")
    if set(found) != {(key, run) for key in variants for run in runs} or len(found) != len(results):
        return [*errors, "raw report does not hold each variant and run exactly once"]
    median = statistics.median_low([found[paced, run][0]["p95_ms"] for run in runs])
    if not math.isclose(median, metrics["reference_p95_ms"], rel_tol=1e-9):
        errors.append("reference_p95_ms does not match the raw report")
    fewest = min(found[paced, run][0]["variant"]["requests"] for run in runs)
    if metrics["reference_requests"] != fewest:
        errors.append("reference_requests does not match the raw report")
    if metrics["sweep_measurements"] != len(results) or metrics["runs"] != len(runs):
        errors.append("run counts do not match the raw report")
    return errors


def check_installs(workload: dict, installs: list, metrics: dict) -> list[str]:
    """Every clean install must be there, have worked and support the summary."""
    if sorted(install["run"] for install in installs) != list(range(workload["clean_installs"])):
        return ["raw report does not hold each clean install exactly once"]
    for install in installs:
        if install["error"] is not None:
            return [f"clean install {install['run']} failed"]
        if not workload["network_after_dependency_fetch"] and install["networks"] != ["lo"]:
            return [f"clean install {install['run']} was not cut off from the network"]
        for name in ("startup_ms", "restart_ms", "idle_rss_mib", "binary_bytes"):
            value = install[name]
            if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
                return [f"unusable {name} for clean install {install['run']}"]
    summary = {
        "clean_install_failures": 0,
        "clean_install_runs": len(installs),
        "restarts": len(installs),
        "startup_ms": max(max(i["startup_ms"], i["restart_ms"]) for i in installs),
        "idle_rss_mib": max(i["idle_rss_mib"] for i in installs),
        "binary_bytes": max(i["binary_bytes"] for i in installs),
    }
    wrong = [name for name, value in summary.items() if metrics[name] != value]
    return [f"{name} does not match the raw report" for name in wrong]


def variant_median(results: list, variant: tuple, name: str) -> float:
    return statistics.median(
        result[name]
        for result in results
        if (
            result["variant"]["clients"],
            result["variant"]["writes_per_second"],
            result["variant"]["duplicate_percent"],
        )
        == variant
    )


def measurement_keys(results: list) -> list[str]:
    """Which run and load each measurement is for, in a comparable form."""
    return sorted(json.dumps([r["run"], r["variant"]], sort_keys=True) for r in results)


def check_regression(workload: dict, reports: list, results: list, baseline: str) -> list[str]:
    """Compares with paired runs of the last accepted commit. The limits are the
    project's defaults: 10% for p95 and memory, and 5% for throughput."""
    earlier = [
        result
        for report in reports
        if report.get("baseline_commit") == baseline
        for result in report["baseline_results"]
    ]
    if not earlier:
        return [f"no paired measurements of the accepted baseline {baseline}"]
    # One report comes from one benchmark process, which alternates the servers.
    for report in reports:
        ours, theirs = (report.get(name, []) for name in ("results", "baseline_results"))
        if (ours or theirs) and (
            report.get("baseline_commit") != baseline
            or measurement_keys(ours) != measurement_keys(theirs)
        ):
            return ["measurements are not paired with the baseline in the same report"]
    reference = workload["reference"]
    paced = (reference["clients"], reference["writes_per_second"], 0)
    medians = [
        result["p95_ms"]
        for result in earlier
        if result["variant"]["writes_per_second"] == reference["writes_per_second"]
    ]
    summary = {
        "reference_p95_ms": statistics.median_low(medians or [math.nan]),
        "reference_requests": min(
            (r["variant"]["requests"] for r in earlier if r["variant"]["writes_per_second"]),
            default=0,
        ),
        "sweep_measurements": len(earlier),
        "runs": workload["runs"],
    }
    if errors := check_sweep(workload, earlier, summary):
        return [f"baseline: {error}" for error in errors]
    variants = {paced} | {
        (clients, 0, round(ratio * 100))
        for clients in workload["clients"]
        for ratio in workload["duplicate_ratios"]
    }
    for variant in sorted(variants):
        for name, limit in (("p95_ms", 1.10), ("peak_rss_kib", 1.10)):
            if variant_median(results, variant, name) > limit * variant_median(earlier, variant, name):
                errors.append(f"{name} regressed for variant {variant}")
        for name in ("attempts_per_second", "logical_events_per_second"):
            if variant_median(results, variant, name) < 0.95 * variant_median(earlier, variant, name):
                errors.append(f"{name} regressed for variant {variant}")
    return errors


def accepted_baseline(base: str, step: str) -> str | None:
    """The tested commit of the evidence for the newest inputs accepted on base.

    One merge can add results for several revisions. Only the one matching the
    merged inputs was accepted. After a revert, that is the older evidence for
    the inputs base holds now."""
    pattern = f":(glob)verification/{step}/results/*/manifest.json"
    log = git("log", "--diff-filter=A", "--format=commit %H", "--name-only", base, "--", pattern)
    merge, passed = "", []
    for line in filter(None, log.decode().splitlines()):
        if line.startswith("commit "):
            merge = line.removeprefix("commit ")
            continue
        manifest = json.loads(show(base, line))
        if manifest["decision"] == "PASS":
            passed.append((merge, manifest))
    # Newest first. The inputs base holds now come before any it held earlier.
    current = input_digest(base)
    for merge, manifest in passed:
        if manifest["input_digest"] == current:
            return manifest["commit"]
    for merge, manifest in passed:
        if manifest["input_digest"] == input_digest(merge):
            return manifest["commit"]
    if passed:
        raise GateError(f"{step} has published results, but none match the inputs merged with them")
    return None


def check_decisions(decisions: list, metrics: dict) -> list[str]:
    """Recomputes the policy summary. Each decision is the expected answer, the
    given one (null after a storage failure) and the nanoseconds it took."""
    for expected, actual, time in decisions:
        if type(expected) is not bool or type(actual) not in (bool, type(None)) or not is_count(time):
            return ["raw report holds an unusable decision"]
    allowed = sum(expected for expected, _, _ in decisions)
    if not len(decisions) <= 10 * allowed <= 9 * len(decisions) or not decisions:
        return ["raw report does not test both allowed and denied access"]
    p95 = sorted(time for _, _, time in decisions)[math.ceil(len(decisions) * 95 / 100) - 1]
    if (
        metrics["policy_decisions"] != len(decisions)
        or metrics["policy_mismatches"] != sum(actual is not expected for expected, actual, _ in decisions)
        or not math.isclose(metrics["check_p95_ms"], p95 / 1e6, rel_tol=1e-9)
    ):
        return ["policy metrics do not match the raw report"]
    return []


def check_backlogs(workload: dict, runs: list, metrics: dict) -> list[str]:
    """Every backlog run must be there, be complete and support the summary."""
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each backlog run exactly once"]
    counts = ("backlog", "jobs_lost", "arrivals_during_drain", "steady_requests", "events", "attempts", "provider_calls", "max_attempts_per_event", "unfinished_jobs", "wrong_results")
    for run in runs:
        if bad := [name for name in counts if type(run.get(name)) is not int or run[name] < 0]:
            return [f"unusable {bad[0]} for backlog run {run['run']}"]
        sent = run["backlog"] + run["steady_requests"] + run["arrivals_during_drain"]
        # One more may have been on its way when the backlog ran out.
        if run["steady_requests"] < workload["steady_requests"] or run["events"] not in (sent, sent + 1):
            return [f"backlog run {run['run']} did not measure the whole workload"]
        for name in ("drain_seconds", "oldest_job_age_seconds", "capture_p50_ms", "capture_p95_ms", "capture_p99_ms", "lag_p50_ms", "lag_p95_ms", "lag_p99_ms"):
            value = run.get(name)
            if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
                return [f"unusable {name} for backlog run {run['run']}"]
        if any(not run[f"{kind}_p50_ms"] <= run[f"{kind}_p95_ms"] <= run[f"{kind}_p99_ms"] for kind in ("capture", "lag")):
            return [f"contradictory times for backlog run {run['run']}"]
        if run["jobs_lost"] < 1:
            return [f"backlog run {run['run']} lost no worker with jobs in hand"]
        if run["drain_seconds"] < workload["lease_seconds"]:
            return [f"backlog run {run['run']} drained before the lost leases could expire"]
        # Arrivals start once that worker is gone, so not quite the whole drain.
        if run["arrivals_during_drain"] < workload["arrivals_per_second"] * run["drain_seconds"] / 2:
            return [f"backlog run {run['run']} had too few arrivals while it drained"]
        # Every injected failure costs another call, and every call a claim. Half
        # the expected number leaves room for chance.
        failures = run["backlog"] * workload["first_attempt_failure_ratio"] / 2
        called = run["events"] + failures <= run["provider_calls"] <= run["attempts"]
        if not called or run["max_attempts_per_event"] < 2:
            return [f"backlog run {run['run']} shows no injected failures"]
    summary = {
        "backlog_runs": len(runs),
        "backlog_jobs": min(run["backlog"] for run in runs),
        "drain_jobs_per_second": min(run["backlog"] / run["drain_seconds"] for run in runs),
        "unfinished_jobs": sum(run["unfinished_jobs"] for run in runs),
        "wrong_results": sum(run["wrong_results"] for run in runs),
        "max_attempts_per_event": max(run["max_attempts_per_event"] for run in runs),
        "steady_capture_p95_ms": statistics.median_low([run["capture_p95_ms"] for run in runs]),
        "steady_lag_p95_ms": max(run["lag_p95_ms"] for run in runs),
    }
    wrong = [name for name, value in summary.items() if not math.isclose(metrics[name], value, rel_tol=1e-9)]
    return [f"{name} does not match the raw report" for name in wrong]


def problem_in_runs(runs: list, counts: tuple, percentiles: tuple) -> str | None:
    """Finds a run that is missing, repeated or holds an unusable figure."""
    if not runs or any(type(run.get(name)) is not int or run[name] < 0 for run in runs for name in counts):
        return "raw report holds no runs or an unusable count"
    for run in runs:
        for name in percentiles:
            values = [run[name][part] for part in ("p50", "p95", "p99")]
            if not all(is_time(value) for value in values):
                return f"unusable {name} times in run {run['run']}"
            if values != sorted(values):
                return f"contradictory {name} times in run {run['run']}"
    return None


def unlike(metrics: dict, summary: dict) -> list[str]:
    wrong = [name for name, value in summary.items() if not math.isclose(metrics[name], value, rel_tol=1e-9)]
    return [f"{name} does not match the raw report" for name in wrong]


def check_index(workload: dict, runs: list, metrics: dict) -> list[str]:
    """Every size must be measured in every run, with changes in it."""
    counts = ("run", "events", "replaced", "removed", "indexed", "mismatches", "queries")
    if problem := problem_in_runs(runs, counts, ("first", "warm")):
        return [problem]
    expected = sorted((run, size) for run in range(workload["runs"]) for size in workload["profiles"])
    if sorted((run["run"], run["events"]) for run in runs) != expected:
        return ["raw report does not hold each size exactly once per run"]
    for run in runs:
        if run["queries"] < workload["queries_per_profile"] or not run["replaced"] or not run["removed"]:
            return [f"index run {run['run']} did not measure the whole workload"]
        if run["indexed"] != run["events"] - run["removed"]:
            return [f"index run {run['run']} does not hold every event"]
        if type(run["rebuild_seconds"]) is not float or not 0 < run["rebuild_seconds"] < math.inf:
            return [f"unusable rebuild time in run {run['run']}"]
    large = [run for run in runs if run["events"] == max(workload["profiles"])]
    return unlike(metrics, {
        "index_runs": len(large),
        "largest_profile_events": max(workload["profiles"]),
        "rebuild_mismatches": sum(run["mismatches"] for run in runs),
        "rebuild_seconds": max(run["rebuild_seconds"] for run in large),
        "query_p95_ms": max(max(run["first"]["p95"], run["warm"]["p95"]) for run in large),
    })


def problem_in_times(name: str, kind: dict) -> str | None:
    times, summary = kind["all_ms"], kind["times"]
    if kind["count"] != len(times) or not times or not all(is_time(time) for time in times):
        return f"the {name} holds unusable times"
    if any(nearest_rank(times, share) != summary[f"p{share}"] for share in (50, 95, 99)):
        return f"the times of the {name} do not support its summary"
    return None


def problem_in_load(name: str, load: dict, seconds: int, per_second: int) -> str | None:
    """Every request must have been sent, and its times must support the summary."""
    if load["seconds"] != seconds or load["requests_per_second"] != per_second:
        return f"the {name} load is not that of the workload"
    if not all(type(load[count]) is int and load[count] >= 0 for count in ("failed", "never_visible", "unauthorized", "results")):
        return f"the {name} load holds an unusable count"
    kinds = [load[kind] for kind in ("recall", "batch", "capture", "visible")]
    for kind in kinds:
        if problem := problem_in_times(f"{name} load", kind):
            return problem
    sent = seconds * per_second
    recalls, batches, captures, visible = (kind["count"] for kind in kinds)
    if recalls + batches + captures + load["failed"] != sent:
        return f"the {name} load did not send every request"
    # Of 25, five are captures and two are recalls of seven scopes. One capture in ten is followed.
    if not load["failed"] and (5 * captures, 25 * batches, 10 * (visible + load["never_visible"])) != (sent, 2 * sent, captures):
        return f"the {name} load has another mix"
    if load["results"] < recalls + batches:
        return f"the {name} load found almost nothing"
    return None if is_time(load["server_cpu_s"]) else f"the {name} load holds an unusable time"


def check_scale(workload: dict, builds: list, scales: list, metrics: dict) -> list[str]:
    size = workload["scale_events"]
    profile = {"runs": workload["index_builds"], "profiles": [size], "queries_per_profile": workload["queries_per_build"]}
    named = metrics | {"index_runs": metrics["index_builds"], "largest_profile_events": metrics["scale_events"]}
    if errors := check_index(profile, builds, named):
        return errors
    if len(scales) != 1 or scales[0]["events"] != size:
        return ["raw report does not hold one load on all events"]
    scale = scales[0]
    for name in ("steady", "burst"):
        wanted = workload[f"{name}_seconds"], workload[f"{name}_requests_per_second"]
        if problem := problem_in_load(name, scale[name], *wanted):
            return [problem]
    steady, burst = scale["steady"], scale["burst"]
    if scale["captured"] != steady["capture"]["count"] + burst["capture"]["count"]:
        return ["not every acknowledged event was looked up"]
    if scale["looked_for"] != sum(load["visible"]["count"] + load["never_visible"] for load in (steady, burst)):
        return ["not every followed event was searched for"]
    if len(scale["starts"]) != workload["cold_starts"]:
        return ["raw report does not hold every start"]
    for start in scale["starts"]:
        if problem := problem_in_times("cold start", start["first"]):
            return [problem]
        # A negative count could hide what another start has returned.
        is_counted = type(start["unauthorized"]) is int and start["unauthorized"] >= 0
        if start["first"]["count"] != 100 or not is_time(start["searchable_s"]) or not is_counted:
            return ["a cold start was not measured"]
    if not all(is_count(scale[name]) for name in ("store_bytes_before", "store_bytes_after", "peak_rss_kib")):
        return ["raw report holds an unusable size"]
    p99 = lambda load: nearest_rank(load["recall"]["all_ms"] + load["batch"]["all_ms"], 99)
    return unlike(metrics, {
        "recall_p95_ms": steady["recall"]["times"]["p95"],
        "batch_p95_ms": steady["batch"]["times"]["p95"],
        "recall_p99_ms": p99(steady),
        "burst_p99_ms": p99(burst),
        "capture_p95_ms": steady["capture"]["times"]["p95"],
        "visible_p95_ms": max(load["visible"]["times"]["p95"] for load in (steady, burst)),
        "failed_requests": sum(load["failed"] + load["never_visible"] for load in (steady, burst)),
        "unauthorized_results": sum(part["unauthorized"] for part in (steady, burst, *scale["starts"])),
        "lost_events": scale["lost"],
        "wrongly_found": scale["wrongly_found"],
        "cold_start_s": max(start["searchable_s"] for start in scale["starts"]),
        "scale_peak_rss_mib": scale["peak_rss_kib"] / 1024,
    })


def check_visibility(workload: dict, runs: list, metrics: dict) -> list[str]:
    counts = ("run", "events", "never_visible", "duplicates")
    if problem := problem_in_runs(runs, counts, ("capture", "visible")):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    if any(run["events"] != workload["events_per_run"] for run in runs):
        return ["a run did not measure the whole workload"]
    return unlike(metrics, {
        "visibility_runs": len(runs),
        "visibility_events": sum(run["events"] for run in runs),
        "visible_p95_ms": max(run["visible"]["p95"] for run in runs),
        "never_visible": sum(run["never_visible"] for run in runs),
        "duplicate_results": sum(run["duplicates"] for run in runs),
        "capture_p95_ms": statistics.median_low([run["capture"]["p95"] for run in runs]),
    })


def are_starts(starts: list) -> bool:
    return all(0 < start["ready_ms"] < math.inf and 0 < start["idle_rss_mib"] < math.inf for start in starts)


def check_containers(workload: dict, starts: list, metrics: dict) -> list[str]:
    if len(starts) != workload["container_starts"] or not are_starts(starts):
        return ["raw report does not hold each container start"]
    return unlike(metrics, {
        "container_starts": len(starts),
        "container_ready_ms": max(start["ready_ms"] for start in starts),
        "container_idle_rss_mib": max(start["idle_rss_mib"] for start in starts),
    })


def check_recalls(workload: dict, runs: list, starts: list, metrics: dict) -> list[str]:
    counts = ("run", "events", "recalls", "captures", "errors", "unauthorized", "results")
    if problem := problem_in_runs(runs, counts, ("recall", "capture")):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    share = workload["recalls_per_second"] / workload["writes_per_second"]
    times = []
    for run in runs:
        if run["events"] != workload["events"] or run["recalls"] != share * run["captures"]:
            return [f"run {run['run']} did not measure the workload"]
        if len(run["recall_ms"]) != run["recalls"] or nearest_rank(run["recall_ms"], 95) != run["recall"]["p95"]:
            return [f"the recall times of run {run['run']} do not support its summary"]
        # Mostly empty answers would be fast and would prove nothing.
        if run["results"] < run["recalls"]:
            return [f"run {run['run']} found almost nothing"]
        times += run["recall_ms"]
    if not are_starts(starts):
        return ["unusable container start"]
    return unlike(metrics, {
        "recall_runs": len(runs),
        "recall_requests": len(times),
        "recall_p95_ms": statistics.median_low([run["recall"]["p95"] for run in runs]),
        "recall_p99_ms": nearest_rank(times, 99),
        "recall_errors": sum(run["errors"] for run in runs),
        "unauthorized_results": sum(run["unauthorized"] for run in runs),
        "capture_p95_ms": statistics.median_low([run["capture"]["p95"] for run in runs]),
        "container_starts": len(starts),
    })


def check_batches(batches: list, metrics: dict) -> list[str]:
    """Each batch holds the expected and given answer for every scope (null if
    there was none), and the nanoseconds that its access checks took."""
    for entries, time in batches:
        if not 1 <= len(entries) <= 7 or not is_count(time):
            return ["raw report holds an unusable batch"]
        if any(type(expected) is not bool or type(given) not in (bool, type(None)) for expected, given in entries):
            return ["raw report holds an unusable batch"]
    mixed = sum(len({expected for expected, _ in entries}) == 2 for entries, _ in batches)
    if not batches or 4 * mixed < len(batches):
        return ["raw report holds too few batches with both allowed and denied scopes"]
    return unlike(metrics, {
        "batches": len(batches),
        "policy_mismatches": sum(given is not expected for entries, _ in batches for expected, given in entries),
        "batch_check_p95_ms": nearest_rank([time for _, time in batches], 95) / 1e6,
    })


def check_access(workload: dict, steps: list, rotations: list, metrics: dict) -> list[str]:
    """Each step holds what a reference expected and what happened. Each rotation holds the time that
    replacing a token took in ms, then how many requests had it while it was valid, how many of those
    were refused, how many had it after its withdrawal, and how many of those were answered. The last
    one also counts the requests with the token that is left."""
    if any(len(step) != 2 or {type(answer) for answer in step} != {bool} for step in steps):
        return ["raw report holds an unusable step"]
    allowed = sum(expected for expected, _ in steps)
    if len(steps) != workload["access_steps"] or not len(steps) <= 10 * allowed <= 9 * len(steps):
        return ["raw report does not test both allowed and refused access as often as the workload says"]
    if len(rotations) != workload["rotations"]:
        return ["raw report does not have every rotation"]
    for time, valid, refused, late, accepted in rotations:
        counts = is_count(valid) and is_count(late) and {type(refused), type(accepted)} == {int}
        if not is_time(time) or not counts or not 0 <= refused <= valid or not 0 <= accepted <= late:
            return ["raw report holds an unusable rotation"]
    return unlike(metrics, {
        "access_steps": len(steps),
        "access_mismatches": sum(expected is not given for expected, given in steps),
        "rotations": len(rotations),
        "refused_while_valid": sum(refused for _, _, refused, _, _ in rotations),
        "accepted_after_withdrawal": sum(accepted for *_, accepted in rotations),
        "rotation_max_ms": max(time for time, *_ in rotations),
    })


def check_lifecycle(workload: dict, rows: list, metrics: dict) -> list[str]:
    """Each cycle holds how long the server was away for each change, and what was lost or differs after them."""
    times = ("restart_ms", "resize_ms", "rollback_ms", "upgrade_ms", "export_ms")
    checks = ("resent_once", "old_token_refused", "second_refused", "same_history", "same_search", "withdrawn_elsewhere")
    if [row.get("cycle") for row in rows] != list(range(workload["lifecycle_cycles"])):
        return ["raw report does not have every cycle"]
    numbers = ("cycle", "stored_before", "stored", "resent", "exported", "lost", "different", "disk_bytes")
    stored = workload["events_before"]
    for row in rows:
        if set(row) != {*numbers, *times, *checks} or {type(row[name]) for name in numbers} != {int}:
            return ["raw report holds an unusable cycle"]
        counts = is_count(row["resent"]) and is_count(row["exported"]) and is_count(row["disk_bytes"])
        if not counts or not all(is_time(row[name]) for name in times) or {type(row[name]) for name in checks} != {bool}:
            return ["raw report holds an unusable cycle"]
        if not 0 <= row["lost"] <= row["stored"] or not 0 <= row["different"] <= row["stored"]:
            return ["raw report holds an unusable cycle"]
        # Something was stored during each.
        if not stored <= row["stored_before"] < row["stored"]:
            return ["raw report does not store events in every cycle"]
        stored = row["stored"]
    return unlike(metrics, {
        "lifecycle_cycles": len(rows),
        "lifecycle_events": stored,
        "lifecycle_resent": sum(row["resent"] for row in rows),
        "lifecycle_stored_twice": sum(abs(row["exported"] - row["stored"]) for row in rows),
        "lifecycle_lost": sum(row["lost"] for row in rows),
        "lifecycle_different": sum(row["different"] for row in rows),
        "lifecycle_failed_checks": sum(not row[name] for row in rows for name in checks),
        "lifecycle_max_downtime_ms": max(row[name] for row in rows for name in times),
        "lifecycle_peak_disk_bytes": max(row["disk_bytes"] for row in rows),
    })


def check_encrypted(workload: dict, runs: list, metrics: dict) -> list[str]:
    """A run has how many silent clients held a place until its last answer had come, and its answers. Each of those
    holds the time from connecting to its end in ms, and whether it was the right one."""
    # Two runs with half of them each, or one with the clients and one with the answers, would not show the same.
    if len(runs) != 1:
        return ["raw report does not have exactly one encrypted run"]
    [(silent, answers)] = runs
    if silent != workload["silent_clients"] or type(silent) is not int:
        return ["raw report does not have every silent client"]
    if len(answers) != workload["encrypted_requests"]:
        return ["raw report does not have every encrypted request"]
    if any(len(answer) != 2 or not is_time(answer[0]) or type(answer[1]) is not bool for answer in answers):
        return ["raw report holds an unusable answer"]
    return unlike(metrics, {
        "silent_clients": silent,
        "encrypted_requests": len(answers),
        "encrypted_failed": sum(not right for _, right in answers),
        "encrypted_max_ms": max(time for time, _ in answers),
    })


def check_key_changes(workload: dict, rows: list, metrics: dict) -> list[str]:
    """Each change of keys holds how long its change of access was pending in ms, whether it was stored outside, and how
    many requests were refused meanwhile."""
    if len(rows) != workload["key_changes"]:
        return ["raw report does not have every change of keys"]
    for row in rows:
        whole = isinstance(row, list) and len(row) == 3 and is_time(row[0]) and type(row[1]) is bool
        if not whole or type(row[2]) is not int or row[2] < 0:
            return ["raw report holds an unusable change of keys"]
    return unlike(metrics, {
        "key_changes": len(rows),
        "key_requests_refused": sum(refused for _, _, refused in rows),
        "key_changes_not_stored": sum(not stored for _, stored, _ in rows),
        "key_max_pending_ms": max(time for time, _, _ in rows),
    })


def check_moves(workload: dict, rows: list, faults: dict, metrics: dict) -> list[str]:
    """Each tenant holds what both services have in the end, compared with what the application has."""
    counts = ("tenant", "kept", "erased", "lost", "extra", "twice", "compared", "hits", "unauthorized", "unknown", "dropped")
    checks = ("switched", "went_back", "early_refused", "checks_clean")
    kinds = {"failed", "answers_lost", "workers_died", "kills"}
    if [row.get("tenant") for row in rows] != list(range(workload["move_tenants"])):
        return ["raw report does not have every tenant"]
    if set(faults) != kinds or not all(is_count(count) for count in faults.values()) or faults["kills"] != workload["kills"]:
        return ["raw report does not have every kind of fault"]
    for row in rows:
        if set(row) != {*counts, *checks} or {type(row[name]) for name in counts} != {int}:
            return ["raw report holds an unusable tenant"]
        if min(row[name] for name in counts) < 0 or {type(row[name]) for name in checks} != {bool}:
            return ["raw report holds an unusable tenant"]
        # The application stored no more than this, and compared exactly as often.
        most = workload["history"] + workload["live"] + workload["after"]
        if row["kept"] + row["erased"] > most or row["compared"] != workload["comparisons"]:
            return ["raw report does not measure the workload"]
    return unlike(metrics, {
        "move_tenants": len(rows),
        "move_events": sum(row["kept"] for row in rows),
        "move_erased": sum(row["erased"] for row in rows),
        "move_faults": sum(faults.values()),
        "move_comparisons": sum(row["compared"] for row in rows),
        "move_hits": sum(row["hits"] for row in rows),
        "move_lost": sum(row["lost"] for row in rows),
        "move_extra": sum(row["extra"] + row["twice"] for row in rows),
        "move_unauthorized": sum(row["unauthorized"] for row in rows),
        "move_unexplained": sum(row["unknown"] + row["dropped"] for row in rows),
        "move_failed_checks": sum(not row[name] for row in rows for name in checks),
    })


def check_vectors(workload: dict, runs: list, metrics: dict) -> list[str]:
    if problem := problem_in_runs(runs, ("run", "events", "dimension", "peak_rss_kib"), ()):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    groups = [group | {"run": run["run"]} for run in runs for group in run["groups"]]
    if problem := problem_in_runs(groups, ("vectors", "queries", "mismatches"), ("search",)):
        return [problem]
    for run in runs:
        if any(group["queries"] < workload["queries_per_group"] for group in run["groups"]):
            return [f"run {run['run']} did not measure the workload"]
        if [group["name"] for group in run["groups"]] != workload["selectivity"] or not run["peak_rss_kib"]:
            return [f"run {run['run']} did not measure the workload"]
        sizes = [group["vectors"] for group in run["groups"]]
        # An even spread would make the largest group as easy as the others.
        if sizes != sorted(sizes, reverse=True) or sizes[0] < 2 * run["events"] / workload["workspaces"]:
            return [f"the groups of run {run['run']} do not differ in size"]
        # No workspace is smaller than the smallest, and none holds more than all events.
        if sizes[-1] * workload["workspaces"] > run["events"] or sizes[0] > run["events"]:
            return [f"the groups of run {run['run']} do not add up to its events"]
    return unlike(metrics, {
        "vector_runs": len(runs),
        "vector_events": min(run["events"] for run in runs),
        "vector_dimension": min(run["dimension"] for run in runs),
        "exact_mismatches": sum(group["mismatches"] for group in groups),
        "vector_query_p95_ms": statistics.median_low([run["groups"][0]["search"]["p95"] for run in runs]),
        "vector_peak_rss_mib": max(run["peak_rss_kib"] for run in runs) / 1024,
    })


def text_recalls(frozen: str) -> list[tuple[str, float]]:
    """The kind and recall@10 of every frozen query, from its recorded results."""
    found = []
    for query in map(json.loads, frozen.splitlines()):
        hits = len(set(query["found"][:10]) & set(query["relevant"]))
        found.append((query["kind"], hits / min(max(len(query["relevant"]), 1), 10)))
    return found


def check_hybrid(workload: dict, runs: list, quality: dict, frozen: list, metrics: dict) -> list[str]:
    counts = ("run", "events", "recalls", "batches", "captures", "errors", "unauthorized", "results")
    if problem := problem_in_runs(runs, counts, ("recall", "batch", "capture")):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    rates = [workload[f"{name}_per_second"] for name in ("recalls", "batches", "writes")]
    times = {"recall": [], "batch": []}
    for run in runs:
        done = [run["recalls"], run["batches"], run["captures"]]
        if run["events"] != workload["events"] or any(
            count * rates[0] != done[0] * rate for count, rate in zip(done, rates, strict=True)
        ):
            return [f"run {run['run']} did not measure the workload"]
        for name, count in (("recall", run["recalls"]), ("batch", run["batches"])):
            each = run[f"{name}_ms"]
            if len(each) != count or nearest_rank(each, 95) != run[name]["p95"]:
                return [f"the {name} times of run {run['run']} do not support its summary"]
            if min(each) < workload["provider_delay_ms"] and not run["errors"]:
                return [f"a {name} of run {run['run']} cannot have waited for the provider"]
            times[name] += each
        if run["results"] < run["recalls"] + run["batches"]:
            return [f"run {run['run']} found almost nothing"]
    queries = quality["queries"]
    kinds = {query["kind"] for query in queries}
    if kinds != {"reference", "same_word", "other_word"} or not is_count(quality["lexical_changes"] + 1):
        return ["raw report does not compare every kind of query"]
    if [(query["kind"], query["text"]) for query in queries] != frozen:
        return ["raw report does not compare with the frozen results"]
    if any(not 0 <= query[name] <= 1 for query in queries for name in ("text", "hybrid", "meaningless")):
        return ["raw report holds an unusable comparison"]
    differences = [query["hybrid"] - query["text"] for query in queries]
    error = statistics.stdev(differences) / math.sqrt(len(differences))
    return unlike(metrics, {
        "hybrid_runs": len(runs),
        "hybrid_requests": sum(run["recalls"] for run in runs),
        "hybrid_p95_ms": statistics.median_low([run["recall"]["p95"] for run in runs]),
        "hybrid_p99_ms": max(nearest_rank(each, 99) for each in times.values()),
        "batch_p95_ms": statistics.median_low([run["batch"]["p95"] for run in runs]),
        "hybrid_errors": sum(run["errors"] for run in runs),
        "unauthorized_results": sum(run["unauthorized"] for run in runs),
        "capture_p95_ms": statistics.median_low([run["capture"]["p95"] for run in runs]),
        "frozen_queries": len(queries),
        "lexical_changes": quality["lexical_changes"],
        "recall_at_10_difference_lower": statistics.fmean(differences) - 1.96 * error,
    })


def check_facts(workload: dict, runs: list, changes: list, metrics: dict) -> list[str]:
    """Each change holds whether the oracle and the store accepted it, and how
    many questions were asked after it and answered wrongly."""
    counts = ("run", "claims", "most_versions", "questions", "corrections", "errors", "unauthorized", "peak_rss_kib")
    counts += ("scopes", "clients", "read_back")
    if problem := problem_in_runs(runs, counts, ("question", "correction")):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    for run in runs:
        rate = workload["corrections_per_second"] / workload["questions_per_second"]
        if any(run[name] < workload[name] for name in ("claims", "most_versions")) or not run["peak_rss_kib"]:
            return [f"run {run['run']} did not measure the workload"]
        if any(run[name] != workload[name] for name in ("scopes", "clients")):
            return [f"run {run['run']} did not measure the workload"]
        if run["corrections"] < rate * run["questions"] or run["read_back"] != run["corrections"]:
            return [f"run {run['run']} did not measure the workload"]
    for wanted, given, asked, wrong in changes:
        if type(wanted) is not bool or type(given) is not bool or not is_count(asked) or not is_count(wrong + 1):
            return ["raw report holds an unusable change"]
    refused = sum(not wanted for wanted, *_ in changes)
    if not len(changes) < 10 * refused < 9 * len(changes):
        return ["raw report holds too few accepted or refused changes"]
    return unlike(metrics, {
        "oracle_changes": len(changes),
        "oracle_mismatches": sum((wanted is not given) + wrong for wanted, given, _, wrong in changes),
        "fact_runs": len(runs),
        "questions": sum(run["questions"] for run in runs),
        "question_p95_ms": statistics.median_low([run["question"]["p95"] for run in runs]),
        "correction_p95_ms": statistics.median_low([run["correction"]["p95"] for run in runs]),
        "fact_errors": sum(run["errors"] for run in runs),
        "unauthorized_results": sum(run["unauthorized"] for run in runs),
    })


def check_erasures(workload: dict, runs: list, shares: list, metrics: dict) -> list[str]:
    """Each share of the model holds its changes and how many answers were wrong."""
    counts = ("run", "events", "facts", "scopes", "clients", "recalls", "captures", "looked_for", "visible")
    counts += ("errors", "peak_rss_kib")
    if problem := problem_in_runs(runs, counts, ("recall", "capture")):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    for run in runs:
        groups, number = run["groups"], run["run"]
        fixed = ("events", "facts", "scopes", "clients")
        if any(run[name] != workload[name] for name in fixed) or not run["peak_rss_kib"]:
            return [f"run {number} did not measure the workload"]
        if [group["size"] for group in groups] != workload["sizes"]:
            return [f"run {number} did not measure the workload"]
        for group, count in zip(groups, workload["erasures"]):
            if len(group["erase_ms"]) != count or len(group["complete_s"]) != count:
                return [f"run {number} did not complete every erasure"]
            if not all(is_time(time) for time in group["erase_ms"] + group["complete_s"]):
                return [f"run {number} holds an unusable time"]
        if not is_time(run["seconds"]):
            return [f"run {number} holds an unusable time"]
        # Some may be under way when the run ends, and the rate must have been kept.
        for name in ("recalls", "captures"):
            if run[name] < 0.95 * workload[f"{name}_per_second"] * run["seconds"]:
                return [f"run {number} did not keep up its {name}"]
        if run["looked_for"] < sum(workload["erasures"]):
            return [f"run {number} did not look for what was erased"]
    if not all(len(share) == 2 and is_count(share[0]) and is_count(share[1] + 1) for share in shares):
        return ["raw report holds an unusable share of the model"]
    rank = lambda place: [nearest_rank(run["groups"][place]["erase_ms"], 95) for run in runs]
    largest = [run["groups"][2] for run in runs]
    return unlike(metrics, {
        "model_changes": sum(changes for changes, _ in shares),
        "model_mismatches": sum(wrong for _, wrong in shares),
        "erase_runs": len(runs),
        "erase_1_p95_ms": statistics.median_low(rank(0)),
        "erase_100_p95_ms": statistics.median_low(rank(1)),
        "erase_10000_max_ms": max(max(group["erase_ms"]) for group in largest),
        "complete_10000_max_s": max(max(group["complete_s"]) for group in largest),
        "visible_after_erasure": sum(run["visible"] for run in runs),
        "erase_errors": sum(run["errors"] for run in runs),
        "capture_p95_ms": statistics.median_low([run["capture"]["p95"] for run in runs]),
        "recall_p95_ms": statistics.median_low([run["recall"]["p95"] for run in runs]),
    })


def check_restores(workload: dict, runs: list, metrics: dict) -> list[str]:
    counts = ("run", "events", "facts", "scopes", "erased", "checkpoint_bytes", "looked_for", "different", "wrong", "returned")
    if problem := problem_in_runs(runs, counts, ()):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    for run in runs:
        number, disk = run["run"], run["disk"]
        if any(run[name] != workload[name] for name in ("events", "facts", "scopes", "erased")):
            return [f"run {number} did not measure the workload"]
        if not run["checkpoint_bytes"] or run["looked_for"] < workload["looked_for"]:
            return [f"run {number} did not look at what was restored"]
        if not all(is_time(run[name]) for name in ("interval_h", "backup_s", "restore_s", "recovery_s")):
            return [f"run {number} holds an unusable time"]
        if not run["restore_s"] < run["recovery_s"]:
            return [f"run {number} holds an unusable time"]
        both = run["lost"] + run["restored"]
        if len(run["lost"]) != 4 or len(run["restored"]) != 4 or not all(is_count(count + 1) for count in both):
            return [f"run {number} holds unusable records"]
        if run["lost"][0] != run["events"] - run["erased"]:
            return [f"run {number} did not measure the workload"]
        if not is_count(disk["written"]) or not is_count(disk["reserved"] + 1):
            return [f"run {number} did not look at the disk"]
        # Each is the most that was seen at any time.
        if not max(disk["written"], disk["reserved"]) <= disk["all"] <= disk["written"] + disk["reserved"]:
            return [f"run {number} did not look at the disk"]
    differ = lambda run: sum(abs(lost - new) for lost, new in zip(run["lost"], run["restored"]))
    return unlike(metrics, {
        "restore_runs": len(runs),
        "recovery_max_s": max(run["recovery_s"] for run in runs),
        "checkpoint_age_max_h": max(run["interval_h"] + run["backup_s"] / 3600 for run in runs),
        "peak_disk_ratio_max": max(run["disk"]["written"] / run["checkpoint_bytes"] for run in runs),
        "reserved_disk_max_mib": max(run["disk"]["reserved"] / 2**20 for run in runs),
        "record_mismatches": sum(differ(run) + run["different"] + run["wrong"] for run in runs),
        "erased_returned": sum(run["returned"] for run in runs),
    })


def check_transfers(workload: dict, runs: list, histories: list, metrics: dict) -> list[str]:
    counts = ("run", "events", "facts", "scopes", "tenants", "erased", "source_bytes", "export_bytes", "looked_for",
              "different", "wrong", "returned")
    if problem := problem_in_runs(runs, counts, ()):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    for run in runs:
        number = run["run"]
        names = ("events", "facts", "scopes", "tenants")
        if any(run[name] != workload[name] for name in names) or run["erased"] != workload["erased_first"]:
            return [f"run {number} did not measure the workload"]
        if not run["source_bytes"] or not run["export_bytes"] or run["looked_for"] < workload["looked_for"]:
            return [f"run {number} did not look at what was imported"]
        if not all(is_time(run[name]) for name in ("export_s", "import_s", "index_s")):
            return [f"run {number} holds an unusable time"]
        both = run["source"] + run["imported"]
        if len(run["source"]) != 4 or len(run["imported"]) != 4 or not all(is_count(count + 1) for count in both):
            return [f"run {number} holds unusable records"]
        events, _, jobs, changes = run["source"]
        # Each event, fact and erased event has at least one change.
        least = run["events"] + run["facts"] + run["erased"]
        if events != run["events"] - run["erased"] or jobs < events or changes < least:
            return [f"run {number} did not measure the workload"]
    if len(histories) != workload["histories"]:
        return ["raw report does not hold every history"]
    if not all(len(row) == 5 and all(is_count(value + 1) for value in row) for row in histories):
        return ["a history is unusable"]
    differ = lambda run: sum(abs(old - new) for old, new in zip(run["source"], run["imported"]))
    corrections, policies, erasures, wrong, returned = (sum(column) for column in zip(*histories))
    return unlike(metrics, {
        "histories": len(histories),
        "history_corrections": corrections,
        "history_policies": policies,
        "history_erasures": erasures,
        "history_mismatches": wrong,
        "history_erased_returned": returned,
        "transfer_runs": len(runs),
        "transfer_max_s": max(run["export_s"] + run["import_s"] + run["index_s"] for run in runs),
        "export_ratio_max": max(run["export_bytes"] / run["source_bytes"] for run in runs),
        "record_mismatches": sum(differ(run) + run["different"] + run["wrong"] for run in runs),
        "erased_returned": sum(run["returned"] for run in runs),
    })


def ratio_change(rows: list) -> float:
    """The upper end of the 95% interval of the change of a ratio of sums. Each row has its
    group, and for both kinds whether it counts and whether it hits. A group counts as one
    observation. See benchmarks/recall/src/learned.rs."""
    totals = [sum(row[kind][0] for row in rows) for kind in (1, 2)]
    shares = [sum(row[kind][0] and row[kind][1] for row in rows) / totals[kind - 1] for kind in (1, 2)]
    groups = {}
    for group, *kinds in rows:
        parts = [counts * (hits - share) / total for (counts, hits), share, total in zip(kinds, shares, totals)]
        groups[group] = groups.get(group, 0.0) + parts[1] - parts[0]
    square = sum(value * value for value in groups.values())
    return shares[1] - shares[0] + 1.96 * math.sqrt(square * len(groups) / (len(groups) - 1))


def check_beliefs(workload: dict, runs: list, decided: list, frozen: str, shares: list, metrics: dict) -> list[str]:
    counts = ("run", "events", "reviews", "copies", "scopes", "beliefs_per_scope", "clients", "recalls", "captures")
    counts += ("stale", "errors", "claims", "unsupported_claims", "policies", "unsupported_policies", "peak_rss_kib")
    if problem := problem_in_runs(runs, counts, ("recall", "capture")):
        return [problem]
    if sorted(run["run"] for run in runs) != list(range(workload["runs"])):
        return ["raw report does not hold each run exactly once"]
    for run in runs:
        number = run["run"]
        fixed = ("events", "reviews", "scopes", "beliefs_per_scope", "clients", "policies")
        if any(run[name] != workload[name] for name in fixed) or not run["peak_rss_kib"]:
            return [f"run {number} did not measure the workload"]
        if abs(100 * run["copies"] / run["reviews"] - workload["copied_percent"]) > 5:
            return [f"run {number} did not measure the workload"]
        # Nearly all beliefs have a review.
        if not 0.99 <= run["claims"] / (run["scopes"] * run["beliefs_per_scope"]) <= 1:
            return [f"run {number} did not check its beliefs"]
        if not is_time(run["seconds"]) or run["seconds"] < 0.95 * workload["seconds"]:
            return [f"run {number} was too short"]
        for name, rate in (("recalls", "recalls_per_second"), ("captures", "reviews_per_second")):
            if run[name] < 0.95 * workload[rate] * run["seconds"]:
                return [f"run {number} did not keep up its {name}"]
    if not all(len(share) == 2 and is_count(share[0]) and is_count(share[1] + 1) for share in shares):
        return ["raw report holds an unusable share of the model"]
    questions = [json.loads(line) for line in frozen.splitlines()[1:]]
    if len(questions) != workload["split_queries"] or len(decided) != len(questions):
        return ["raw report does not hold each question of the split"]
    answers = [(each["by_events"], each["by_beliefs"]) for each in decided]
    if any(type(answer) is not bool for pair in answers for answer in pair):
        return ["raw report holds an unusable decision"]
    if not all(any(column) for column in zip(*answers)):
        return ["raw report has no subject that was proposed"]
    pairs = [(question["workspace"], question["rejected"], pair) for question, pair in zip(questions, answers)]
    return unlike(metrics, {
        "model_changes": sum(changes for changes, _ in shares),
        "model_mismatches": sum(wrong for _, wrong in shares),
        "belief_runs": len(runs),
        "belief_recall_p95_ms": statistics.median_low([run["recall"]["p95"] for run in runs]),
        "capture_p95_ms": statistics.median_low([run["capture"]["p95"] for run in runs]),
        "stale_answers": sum(run["stale"] for run in runs),
        "belief_errors": sum(run["errors"] for run in runs),
        "unsupported_claims": sum(run["unsupported_claims"] for run in runs),
        "unsupported_policies": sum(run["unsupported_policies"] for run in runs),
        "split_queries": len(decided),
        # Not measured: the benchmark configures no model.
        "model_calls": 0,
        "repeated_rejection_change_upper": ratio_change(
            [(group, *((proposed, rejected) for proposed in pair)) for group, rejected, pair in pairs]
        ),
        "wrongly_avoided_change_upper": ratio_change(
            [(group, *((not rejected, not proposed) for proposed in pair)) for group, rejected, pair in pairs]
        ),
    })


def check_suggestions(workload: dict, answers: list, metrics: dict) -> list[str]:
    """Each answer of the stand-in holds how many suggestions it had, how many were
    accepted, whether that was wrong, and how many of those had no quote."""
    fits = lambda proposed, accepted, wrong, unsupported: (
        0 <= accepted <= min(proposed, 8) and wrong in (0, 1) and 0 <= unsupported <= accepted
    )
    if not all(len(answer) == 4 and all(type(number) is int for number in answer) and fits(*answer) for answer in answers):
        return ["raw report holds an unusable answer"]
    proposed, accepted = (sum(answer[place] for answer in answers) for place in (0, 1))
    if len(answers) != workload["answers"] or not len(answers) < accepted < proposed:
        return ["raw report did not measure the workload"]
    return unlike(metrics, {
        "answers": len(answers),
        "answer_mismatches": sum(wrong for *_, wrong, _ in answers),
        "unsupported_suggestions": sum(unsupported for *_, unsupported in answers),
    })


QUESTION_TYPES = (
    "single-session-user", "single-session-assistant", "single-session-preference",
    "multi-session", "temporal-reasoning", "knowledge-update",
)


def check_evals(workload: dict, rows: list, metrics: dict) -> list[str]:
    """Each answer holds how it was made, the number and type of its question, whether that has no answer,
    whether the answer was in what the reader got, and whether it was scored as correct."""
    names = workload["backends"] + workload["controls"]
    if not all(len(row) == 6 and row[0] in names and all(type(value) is bool for value in row[3:]) for row in rows):
        return ["raw report holds an unusable answer"]
    asked = {name: sorted(tuple(row[1:4]) for row in rows if row[0] == name) for name in names}
    first = asked[names[0]]
    kinds = [(kind, none) for _, kind, none in first]
    # The six types and those without an answer are equally many.
    each = workload["questions"] // 7
    even = all(kinds.count((kind, False)) == each for kind in QUESTION_TYPES)
    even = even and sum(none for _, none in kinds) == each and {kind for kind, _ in kinds} == set(QUESTION_TYPES)
    whole = [number for number, *_ in first] == list(range(workload["questions"]))
    if not even or not whole or any(each != first for each in asked.values()):
        return ["raw report does not hold each question for each backend"]
    needed = [row for row in rows if not row[3]]
    whole = [correct for backend, *_, correct in rows if backend == "full-history"]
    return unlike(metrics, {
        "eval_questions": workload["questions"],
        "eval_backends": len(workload["backends"]),
        "eval_missing": len(names) * workload["questions"] - len(rows),
        "eval_label_mismatches": sum(correct is not (none or there) for *_, none, there, correct in rows),
        "eval_missed_evidence": sum(backend in workload["backends"] and not there for backend, *_, there, _ in needed),
        "eval_no_memory_correct": sum(backend == "no-memory" and correct for backend, *_, correct in needed),
        "eval_full_history_accuracy": sum(whole) / len(whole),
    })


def nearest_rank(values: list, percent: int) -> float:
    return sorted(values)[math.ceil(len(values) * percent / 100) - 1]


def problem_in_copies(workload: dict, run: dict) -> str | None:
    """Every scope of the workload must have been searched with and without a copy."""
    name, groups = f"run {run['run']} of {run['shape']}", run["groups"]
    if [group["vectors"] for group in groups] != workload["copied_scopes"]:
        return f"{name} did not measure the workload"
    queries = workload["queries_per_scope"]
    for group in groups:
        if group["queries"] != queries or group["checked"] * workload["checked_one_in"] != queries:
            return f"{name} did not ask every query"
        counts = [group[count] for count in ("mismatches", "wrong", "declined", "answered")]
        if not all(type(count) is int and 0 <= count <= queries for count in counts):
            return f"{name} holds an unusable count"
        # Without a copy, there would be nothing to compare.
        if group["declined"] + group["answered"] != (queries if group["vectors"] >= workload["smallest_copy"] else 0):
            return f"{name} did not use the copies as the workload says"
        times = [group["first_ms"], *(group[way][part] for way in ("with", "without") for part in ("p50", "p95", "p99"))]
        if not all(is_time(time) for time in times):
            return f"{name} holds an unusable time"
        if any(not group[way]["p50"] <= group[way]["p95"] <= group[way]["p99"] for way in ("with", "without")):
            return f"{name} holds contradictory times"
    return None if is_count(run["copied_bytes"]) and is_count(run["peak_rss_kib"]) else f"{name} holds an unusable size"


def problem_in_graph(workload: dict, graph: dict) -> str | None:
    """The comparison must say what each graph finds, how fast, and what it costs."""
    name, points = f"the graph of {graph['vectors']} vectors", graph["points"]
    if [point["width"] for point in points] != workload["graph_widths"] or not is_time(graph["build_seconds"]):
        return f"{name} was not measured"
    usable = all(0 <= point["recall_at_10"] <= 1 and is_time(point["search"]["p95"]) for point in points)
    return None if usable else f"{name} holds an unusable number"


def check_copies(workload: dict, runs: list, graphs: list, metrics: dict) -> list[str]:
    each = [(shape, run) for shape in workload["shapes"] for run in range(workload["runs_per_shape"])]
    if [(run["shape"], run["run"]) for run in runs] != each:
        return ["raw report does not hold each run exactly once"]
    for run in runs:
        if problem := problem_in_copies(workload, run):
            return [problem]
    compared = [(graph["shape"], graph["vectors"]) for graph in graphs]
    if compared != [(shape, size) for shape in workload["shapes"] for size in workload["copied_scopes"]]:
        return ["raw report does not compare every scope with a graph"]
    for graph in graphs:
        if problem := problem_in_graph(workload, graph):
            return [problem]
    groups = [group for run in runs for group in run["groups"]]
    copied = [group for group in groups if group["vectors"] >= workload["smallest_copy"]]
    most = max(workload["copied_scopes"])
    return unlike(metrics, {
        "copy_runs": len(runs),
        "copy_largest_scope": most,
        "copy_mismatches": sum(group["mismatches"] + group["wrong"] for group in groups),
        "copy_query_p95_ms": max(group["with"]["p95"] for group in groups if group["vectors"] == most),
        "copy_slower_groups": sum(group["with"]["p95"] >= group["without"]["p95"] for group in copied),
        "copy_first_search_ms": max(group["first_ms"] for group in copied),
        "copy_declined_share": sum(group["declined"] for group in copied) / sum(group["queries"] for group in copied),
        "copy_peak_rss_mib": max(run["peak_rss_kib"] for run in runs) / 1024,
    })


def check_raw(
    ref: str, folder: str, names: list[str], workload: dict, metrics: dict, baseline: str | None
) -> list[str]:
    """metrics.json must be exactly what the raw reports say."""
    combined, results, installs, decisions, backlogs = {}, [], [], [], []
    index, visibility, recalls, starts = [], [], [], []
    batches, vectors, hybrid, quality = [], [], [], None
    facts, changes, erasures, model = [], [], [], []
    beliefs, decided, answers, restores = [], [], [], []
    transfers, histories, builds, scales = [], [], [], []
    copies, graphs, evals = [], [], []
    steps, rotations, cycles, moves, faults = [], [], [], [], {}
    encrypted, key_changes = [], []
    reports = [json.loads(show(ref, f"{folder}/{name}")) for name in names]
    for report in reports:
        if report.get("error") is not None:
            return [f"the run failed: {report['error']}"]
        if repeated := combined.keys() & report["metrics"].keys():
            return [f"metrics reported more than once: {', '.join(sorted(repeated))}"]
        combined |= report["metrics"]
        results += report.get("results", [])
        installs += report.get("installs", [])
        decisions += report.get("decisions", [])
        backlogs += report.get("backlogs", [])
        index += report.get("index", [])
        visibility += report.get("visibility", [])
        recalls += report.get("recall", [])
        starts += report.get("container_starts", [])
        batches += report.get("batch_decisions", [])
        vectors += report.get("vectors", [])
        hybrid += report.get("hybrid", [])
        quality = report.get("quality", quality)
        facts += report.get("facts", [])
        changes += report.get("oracle", [])
        erasures += report.get("erasures", [])
        model += report.get("model", [])
        beliefs += report.get("beliefs", [])
        decided += report.get("decided", [])
        answers += report.get("answers", [])
        restores += report.get("restores", [])
        transfers += report.get("transfers", [])
        builds += report.get("builds", [])
        scales += [report["scale"]] if report.get("scale") else []
        copies += report.get("copies", [])
        graphs += report.get("graphs", [])
        histories += report.get("histories", [])
        evals += report.get("evals", [])
        steps += report.get("access_steps", [])
        rotations += report.get("rotations", [])
        cycles += report.get("lifecycle", [])
        moves += report.get("moves", [])
        key_changes += report.get("key_changes", [])
        if report.keys() & {"silent", "encrypted"}:
            encrypted.append((report.get("silent"), report.get("encrypted", [])))
        counts = dict(report.get("move_faults", {}))
        if repeated := faults.keys() & counts.keys():
            return [f"faults reported more than once: {', '.join(sorted(repeated))}"]
        faults |= counts
    if not names or combined != metrics:
        return ["metrics.json does not match the raw reports"]
    if "clean_installs" in workload:
        errors = check_installs(workload, installs, metrics)
        return errors + (check_containers(workload, starts, metrics) if "container_starts" in workload else [])
    if "decisions" in workload:
        return check_decisions(decisions, metrics)
    if "batches" in workload:
        return check_batches(batches, metrics)
    if "access_steps" in workload:
        return check_access(workload, steps, rotations, metrics)
    if "lifecycle_cycles" in workload:
        return check_lifecycle(workload, cycles, metrics)
    if "encrypted_requests" in workload:
        return check_encrypted(workload, encrypted, metrics)
    if "key_changes" in workload:
        return check_key_changes(workload, key_changes, metrics)
    if "move_tenants" in workload:
        return check_moves(workload, moves, faults, metrics)
    if "queries_per_group" in workload:
        return check_vectors(workload, vectors, metrics)
    if "batches_per_second" in workload:
        frozen = text_recalls(show(ref, "benchmarks/recall/frozen/text-search.jsonl").decode())
        return check_hybrid(workload, hybrid, quality, frozen, metrics)
    if "corrections_per_second" in workload:
        return check_facts(workload, facts, changes, metrics)
    if "split_queries" in workload:
        frozen = show(ref, "benchmarks/recall/frozen/campaign-split.jsonl").decode()
        return check_beliefs(workload, beliefs, decided, frozen, model, metrics)
    if "answers" in workload:
        return check_suggestions(workload, answers, metrics)
    if "erasures" in workload:
        return check_erasures(workload, erasures, model, metrics)
    if "erased_first" in workload:
        return check_transfers(workload, transfers, histories, metrics)
    if "erased" in workload:
        return check_restores(workload, restores, metrics)
    if "backlog" in workload:
        return check_backlogs(workload, backlogs, metrics)
    if "scale_events" in workload:
        return check_scale(workload, builds, scales, metrics)
    if "copied_scopes" in workload:
        return check_copies(workload, copies, graphs, metrics)
    if "controls" in workload:
        return check_evals(workload, evals, metrics)
    if "profiles" in workload:
        return check_index(workload, index, metrics)
    if "events_per_run" in workload:
        return check_visibility(workload, visibility, metrics)
    if "recalls_per_second" in workload:
        return check_recalls(workload, recalls, starts, metrics)
    if "reference" not in workload:
        return []
    errors = check_sweep(workload, results, metrics)
    if baseline and not errors:
        errors = check_regression(workload, reports, results, baseline)
    return errors


def check_outcomes(
    ref: str, rules: str, step: str, folder: str, names: set[str], baseline: str | None
) -> list[str]:
    """The artifacts must show every case and limit defined at `rules` is met."""
    try:
        required = set(re.findall(rf"\b{step}-\d\d\b", show(rules, f"verification/{step}/cases.md").decode()))
        workload = tomllib.loads(show(rules, f"verification/{step}/workload.toml").decode())
        gates = workload["gate"]
        accepted = show(rules, f"verification/{step}/acceptance.md").strip()
        covered = covered_cases(step, show(ref, f"{folder}/tests.xml"))
        metrics = json.loads(show(ref, f"{folder}/metrics.json"))["metrics"]
        review = show(ref, f"{folder}/review.md").decode()
        raw = sorted(name for name in names if RAW_REPORT.fullmatch(name))
        errors = check_raw(ref, folder, raw, workload, metrics, baseline)
    except (GateError, ElementTree.ParseError, ValueError, KeyError, TypeError) as error:
        return [f"unusable artifacts: {error}"]
    if not required or not gates or not accepted:
        errors.append("step defines no cases, no limits or no acceptance criteria")
    if missing := required - covered:
        errors.append(f"cases without a passing test: {', '.join(sorted(missing))}")
    for gate in gates:
        value = metrics.get(gate["metric"])
        number = isinstance(value, (int, float)) and not isinstance(value, bool)
        # Every metric is a count, a size or a time, so none can be negative.
        low, high = gate.get("min", 0), gate.get("max", float("inf"))
        if not number or not math.isfinite(value) or not low <= value <= high:
            errors.append(f"limit not met: {gate['metric']} is {value}")
    if "Decision: PASS" not in review.splitlines():
        errors.append("review.md has no PASS decision")
    return errors


def inputs(ref: str) -> dict[str, tuple[str, str]]:
    return {path: entry for path, entry in tree(ref).items() if not RESULTS.match(path)}


def check_append_only(tested: str, ref: str) -> list[str]:
    """No commit after the tested one may edit or delete a result file."""
    for line in git("rev-list", "--parents", f"{tested}..{ref}").decode().splitlines():
        commit, *parents = line.split()
        after = tree(commit)
        for parent in parents:
            for path, entry in tree(parent).items():
                if RESULTS.match(path) and after.get(path) != entry:
                    return [f"evidence was edited or deleted after testing: {path}"]
    return []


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
    # Published evidence applies to any tree with the same inputs (decision 0002).
    if current and not merged and any(
        inputs(commit) != expected
        for commit in git("rev-list", f"{tested}..{ref}").decode().split()
    ):
        return ["a commit after the tested one changed more than evidence"]
    # Evidence for an earlier revision is published too, so it gets the same check.
    return check_append_only(tested, ref)


def check_integrity(ref: str, folder: str, files: dict, manifest: dict, merged: bool, current: bool) -> list[str]:
    """Reasons a result, whatever its decision, is not a whole and genuine record."""
    tested, checksums = manifest["commit"], manifest["files"]
    errors = check_tested_commit(ref, tested, manifest["input_digest"], merged, current)
    if folder.rsplit("/", 1)[1] != tested:
        errors.append("folder does not match the tested commit")
    if missing := REQUIRED - set(checksums):
        errors.append(f"missing artifacts: {', '.join(sorted(missing))}")
    if not any(RAW_REPORT.fullmatch(name) for name in checksums):
        errors.append("missing artifacts: no raw measurement report")
    present = {path[len(folder) + 1 :] for path in files if path.startswith(f"{folder}/")}
    if present != set(checksums) | {"manifest.json"}:
        errors.append("files do not match the manifest")
    for name in present & set(checksums):
        if hashlib.sha256(show(ref, f"{folder}/{name}")).hexdigest() != checksums[name]:
            errors.append(f"checksum mismatch: {name}")
    return errors


def load_manifest(ref: str, folder: str) -> dict:
    """Raises GateError unless every field the gate relies on is there."""
    try:
        manifest = json.loads(show(ref, f"{folder}/manifest.json"))
        if isinstance(manifest["files"], dict) and all(
            isinstance(manifest[name], str) for name in ("decision", "commit", "input_digest", "performance")
        ):
            return manifest
    except (GateError, ValueError, KeyError, TypeError):
        pass
    raise GateError("manifest is missing or malformed")


def check_result(
    ref: str,
    folder: str,
    files: dict,
    digest: str | None,
    merged: bool,
    baseline: str | None = None,
    historical: bool = False,
) -> list[str]:
    """Returns the reasons one result folder is not valid PASS evidence. As a
    historical record it answers to the requirements of its tested commit, but
    to satisfy a step it must meet the current ones."""
    try:
        manifest = load_manifest(ref, folder)
    except GateError as error:
        return [str(error)]
    if digest is not None and manifest["input_digest"] != digest:
        # Checked first, so old evidence costs no further reads as it piles up.
        return ["evidence is for different inputs"]
    errors = []
    if manifest["decision"] != "PASS":
        errors.append(f"decision is {manifest['decision']}")
    if manifest["performance"] != "isolated":
        errors.append("performance was not measured on an isolated runner")
    errors += check_integrity(ref, folder, files, manifest, merged, digest is not None)
    rules = manifest["commit"] if historical else ref
    names = {*manifest["files"], "manifest.json"}
    return errors or check_outcomes(ref, rules, folder.split("/")[1], folder, names, baseline)


def check_new_results(ref: str, files: dict, published: dict, base: str | None) -> list[str]:
    """Everything published later counts as checked, so nothing unchecked may
    get in, even beside a valid result. A failure needs only a genuine record."""
    errors = []
    current, steps = load_steps(ref)
    folders = {"/".join(path.split("/")[:4]) for path in files if RESULTS.match(path)}
    for folder in sorted(folders):
        if f"{folder}/manifest.json" in published:
            continue
        try:
            manifest = load_manifest(ref, folder)
        except GateError as error:
            errors.append(f"invalid new evidence in {folder}: {error}")
            continue
        if manifest["decision"] in {"FAIL", "BLOCKED"}:
            if reasons := check_integrity(ref, folder, files, manifest, False, False):
                errors.append(f"invalid new evidence in {folder}: {', '.join(reasons)}")
            continue
        step = folder.split("/")[1]
        if steps.get(step, math.inf) > current:
            # Nothing would accept it now, and later it would match no inputs.
            errors.append(f"invalid new evidence in {folder}: {step} is not open in this phase")
            continue
        # It could become the next baseline, so it must meet the current one.
        baseline = accepted_baseline(base, step) if base else None
        if reasons := check_result(ref, folder, files, None, False, baseline, True):
            errors.append(f"invalid new evidence in {folder}: {', '.join(reasons)}")
    return errors


def check_evidence(ref: str, base: str | None = None, merged: bool = False) -> list[str]:
    files, errors = tree(ref), []
    published = tree(base) if base else {}
    for path, (mode, _oid) in files.items():
        if RESULTS.match(path) and mode != "100644":
            errors.append(f"evidence must be a regular, non-executable file: {path}")
    if not merged:
        errors += check_new_results(ref, files, published, base)
    current, steps = load_steps(ref)
    if current not in steps.values():
        errors.append(f"phase {current} has no steps")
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
        baseline = accepted_baseline(base, step) if base else None
        reasons = {
            folder: check_result(
                ref,
                folder,
                files,
                wanted,
                merged or f"{folder}/manifest.json" in published,
                # Published evidence was compared when it was new.
                None if f"{folder}/manifest.json" in published else baseline,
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
    """A writer other than the author must have approved exactly this head. An
    administrator's own changes are exempt while there is no second maintainer
    (decision 0006)."""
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
    if permissions.get(author) == "admin":
        print(f"[NOTICE] no second person has to approve these changes (decision 0006): {', '.join(changed)}")
        return []
    return [f"independent approval of the latest commit is required for: {', '.join(changed)}"]


def provenance() -> str:
    """The input digest of this checkout, or a marker that nothing can match."""
    return "uncommitted" if git("status", "--porcelain").strip() else input_digest("HEAD")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("digest").add_argument("--ref", default="HEAD")
    commands.add_parser("provenance", help="digest of a clean checkout, else 'uncommitted'")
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
        if args.command == "provenance":
            print(provenance())
            return 0
        if args.command == "evidence":
            errors = check_evidence(args.ref, args.base, args.merged)
            if args.base and not args.merged:
                errors = check_history(args.base, args.ref) + errors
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
