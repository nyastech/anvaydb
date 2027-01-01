"""Tests for the merge gate, using throwaway Git repositories."""

import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import clean_install
import verify

ARTIFACTS = {
    "tests.xml": '<testsuites><testcase name="x::v1_01_02_ok"/></testsuites>',
    "metrics.json": '{"metrics": {"p95_ms": 5}}',
    "raw-metrics.json": '{"metrics": {"p95_ms": 5}}',
    "review.md": "Reviewed.\nDecision: PASS\n",
}
STEPS = 'current_phase = {}\n[[step]]\nid = "V1"\nphase = 1\n'
STEP_2 = '[[step]]\nid = "V2"\nphase = 2\n'

SWEEP = {
    "clients": [1, 8],
    "duplicate_ratios": [0.0, 0.5],
    "runs": 3,
    "requests_per_variant": 100,
    "warmup_requests": 10,
    "reference": {"clients": 16, "writes_per_second": 5, "minimum_requests": 100},
}


class GateTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(folder.name)
        self.git("init", "-q", "-b", "main")
        self.write("code.rs", "one")
        self.write("verification/steps.toml", STEPS.format(1))
        self.write("verification/V1/cases.md", "| V1-01 |\n| V1-02 |\n")
        self.write("verification/V1/workload.toml", '[[gate]]\nmetric = "p95_ms"\nmax = 10\n')
        self.write("verification/V1/acceptance.md", "Fast enough.\n")
        self.write(".github/sensitive-paths", "# comment\nscripts/*\n")
        self.base = self.commit()

    def git(self, *args):
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        run = subprocess.run(["git", *identity, *args], check=True, capture_output=True)
        return run.stdout.decode().strip()

    def write(self, path, text):
        Path(path).parent.mkdir(parents=True, exist_ok=True)
        Path(path).write_text(text)

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "x")
        return self.git("rev-parse", "HEAD")

    def add_evidence(self, artifacts=None, **changes):
        commit = self.git("rev-parse", "HEAD")
        folder = f"verification/V1/results/{commit}"
        contents = ARTIFACTS | (artifacts or {})
        # Raw reports agree with the summary unless a test says otherwise.
        if "metrics.json" in contents and "raw-metrics.json" not in (artifacts or {}):
            contents["raw-metrics.json"] = contents["metrics.json"]
        for name, text in contents.items():
            self.write(f"{folder}/{name}", text)
        manifest = {
            "decision": "PASS",
            "commit": commit,
            "input_digest": verify.input_digest("HEAD"),
            "performance": "isolated",
            "files": {
                name: hashlib.sha256(text.encode()).hexdigest() for name, text in contents.items()
            },
        }
        self.write(f"{folder}/manifest.json", json.dumps(manifest | changes))
        self.commit()
        return folder

    def test_missing_evidence_blocks_and_complete_evidence_passes(self):
        self.assertIn("no evidence", verify.check_evidence("HEAD")[0])
        self.add_evidence()
        self.assertEqual(verify.check_evidence("HEAD"), [])

    def test_any_input_change_makes_evidence_stale(self):
        self.add_evidence()
        self.write("code.rs", "two")
        self.commit()
        self.assertIn("different inputs", verify.check_evidence("HEAD")[0])

    def test_artifacts_must_show_passing_cases_and_met_limits(self):
        failing = '<testsuites><testcase name="v1_01_02"><failure/></testcase></testsuites>'
        skipped = '<testsuites><testcase name="v1_01_02"><skipped/></testcase></testsuites>'
        for artifacts, reason in (
            ({"tests.xml": "tests.xml"}, "unusable artifacts"),
            ({"tests.xml": failing}, "failed tests"),
            ({"tests.xml": skipped}, "V1-01, V1-02"),
            ({"tests.xml": '<testsuites><testcase name="v1_01"/></testsuites>'}, "test: V1-02"),
            ({"tests.xml": '<!DOCTYPE a><testsuites/>'}, "document type"),
            ({"metrics.json": '{"metrics": {"p95_ms": 11}}'}, "limit not met"),
            ({"metrics.json": '{"metrics": {"p95_ms": NaN}}'}, "limit not met"),
            ({"metrics.json": '{"metrics": {}}'}, "limit not met"),
            ({"metrics.json": '{"metrics": {"p95_ms": -1}}'}, "limit not met"),
            ({"metrics.json": '{"metrics": {"p95_ms": -Infinity}}'}, "limit not met"),
            ({"metrics.json": '{"metrics": {"p95_ms": -1e999}}'}, "limit not met"),
            ({"raw-metrics.json": '{"metrics": {"p95_ms": 9}}'}, "match the raw reports"),
            ({"review.md": "Decision: FAIL"}, "no PASS decision"),
        ):
            with self.subTest(reason, artifacts=artifacts):
                self.git("reset", "-q", "--hard", self.base)
                self.add_evidence(artifacts)
                self.assertIn(reason, " ".join(verify.check_evidence("HEAD")))

    def sweep(self):
        keys = [(16, 5, 0), (1, 0, 0), (1, 0, 50), (8, 0, 0), (8, 0, 50)]
        return [
            {
                "variant": {
                    "clients": clients,
                    "writes_per_second": rate,
                    "duplicate_percent": duplicates,
                    "requests": 100,
                    "warmup": 10,
                },
                "run": run,
                "p95_ms": 2.0 + run,
            }
            | {name: 100.0 for name in verify.MEASURED if name != "p95_ms"}
            | {"p50_ms": 1.0, "attempts_per_second": rate or 100.0}
            | {"logical_events_per_second": rate or 100.0 - duplicates}
            for run in range(3)
            for clients, rate, duplicates in keys
        ]

    def test_sweep_reports_must_be_complete_and_support_the_summary(self):
        metrics = {
            "reference_p95_ms": 3.0,
            "reference_requests": 100,
            "sweep_measurements": 15,
            "runs": 3,
        }
        self.assertEqual(verify.check_sweep(SWEEP, self.sweep(), metrics), [])
        self.assertTrue(verify.check_sweep(SWEEP, self.sweep()[1:], metrics))
        self.assertTrue(verify.check_sweep(SWEEP, self.sweep() + self.sweep()[:1], metrics))
        self.assertTrue(verify.check_sweep(SWEEP, self.sweep(), metrics | {"reference_p95_ms": 2}))
        self.assertTrue(
            verify.check_sweep(SWEEP, self.sweep(), metrics | {"reference_requests": 999})
        )
        for count in (99, 100.5, float("nan"), float("inf"), True):
            for field in ("requests", "warmup"):
                short = self.sweep()
                short[0]["variant"][field] = 9 if (field, count) == ("warmup", 99) else count
                self.assertTrue(verify.check_sweep(SWEEP, short, metrics), (field, count))
        for name in verify.MEASURED:
            for value in (None, float("nan"), 0, True, "5"):
                broken = self.sweep()
                broken[3][name] = value
                self.assertTrue(verify.check_sweep(SWEEP, broken, metrics), (name, value))

    def test_a_step_needs_acceptance_criteria(self):
        path = Path("verification/V1/acceptance.md")
        for damage in (lambda: path.write_text("\n"), path.unlink):
            self.git("reset", "-q", "--hard", self.base)
            damage()
            self.commit()
            self.add_evidence()
            self.assertIn("acceptance", verify.check_evidence("HEAD")[0])

    def test_policy_metrics_must_follow_from_the_raw_decisions(self):
        # Allowed and denied in turn, taking 1 to 100 microseconds.
        raw = [[index % 2 == 0, index % 2 == 0, (index + 1) * 1_000] for index in range(100)]
        summary = {"policy_decisions": 100, "policy_mismatches": 0, "check_p95_ms": 0.095}

        def check(decisions, **changes):
            reports = {"metrics": summary | changes, "decisions": decisions}
            with unittest.mock.patch.object(verify, "show", return_value=json.dumps(reports)):
                workload = {"decisions": 100}
                return verify.check_raw("HEAD", "x", ["raw-x.json"], workload, summary | changes, None)

        self.assertEqual(check(raw), [])
        for name, value in (("policy_decisions", 101), ("policy_mismatches", 1), ("check_p95_ms", 0.094)):
            self.assertIn("do not match", check(raw, **{name: value})[0], name)
        for answer in (False, None):
            self.assertIn("do not match", check([[True, answer, 1_000], *raw[1:]])[0])
            self.assertEqual(check([[True, answer, 1_000], *raw[1:]], policy_mismatches=1), [])
        self.assertIn("both", check([])[0])
        self.assertIn("both", check([[True, True, 1]] * 100)[0])
        for unusable in ([True, True, 0], [True, True, 1.5], [1, True, 1], [True, 1, 1]):
            self.assertIn("unusable", check([unusable, *raw[1:]])[0], unusable)

    def test_backlog_runs_must_each_support_the_summary(self):
        run = {
            "backlog": 1000, "steady_requests": 50, "arrivals_during_drain": 20, "events": 1071,
            "jobs_lost": 8, "oldest_job_age_seconds": 6.0, "drain_seconds": 5.0, "attempts": 1320, "provider_calls": 1310,
            "capture_p50_ms": 4.0, "capture_p95_ms": 6.0, "capture_p99_ms": 7.0,
            "lag_p50_ms": 100.0, "lag_p95_ms": 200.0, "lag_p99_ms": 300.0,
            "unfinished_jobs": 0, "wrong_results": 0, "max_attempts_per_event": 3,
        }
        workload = {"runs": 2, "backlog": 1000, "steady_requests": 50, "arrivals_per_second": 5, "lease_seconds": 4, "first_attempt_failure_ratio": 0.2}
        summary = {
            "backlog_runs": 2, "backlog_jobs": 1000, "drain_jobs_per_second": 200.0,
            "unfinished_jobs": 0, "wrong_results": 0, "max_attempts_per_event": 3,
            "steady_capture_p95_ms": 6.0, "steady_lag_p95_ms": 200.0,
        }

        def check(change=None, runs=(0, 1), **claimed):
            rows = [run | {"run": number} for number in runs]
            rows[-1] |= change or {}
            return " ".join(verify.check_backlogs(workload, rows, summary | claimed))

        self.assertEqual(check(), "")
        for name in summary:
            self.assertIn(f"{name} does not match", check(**{name: summary[name] + 1}))
        self.assertIn("exactly once", check(runs=(0,)))
        self.assertIn("exactly once", check(runs=(0, 0)))
        for change, reason in (
            ({"steady_requests": 49, "events": 1070}, "whole workload"),
            ({"events": 1080}, "whole workload"),
            ({"drain_seconds": 0}, "unusable"),
            ({"lag_p95_ms": None}, "unusable"),
            ({"capture_p95_ms": 8.0}, "contradictory"),
            ({"provider_calls": 1071, "attempts": 1071}, "injected"),
            ({"max_attempts_per_event": 1}, "injected"),
            ({"jobs_lost": 0}, "lost no worker"),
            ({"jobs_lost": None}, "unusable"),
            ({"drain_seconds": 3.9}, "leases could expire"),
            ({"arrivals_during_drain": 0, "events": 1051}, "too few arrivals"),
            ({"oldest_job_age_seconds": None}, "unusable"),
            ({"unfinished_jobs": -1}, "unusable"),
            ({"wrong_results": -1}, "unusable"),
            ({"provider_calls": 1330}, "injected"),
            ({"unfinished_jobs": 1}, "unfinished_jobs"),
        ):
            self.assertIn(reason, check(change), change)

    def rejects(self, check, runs, changes):
        """Each change to one run must be refused for the reason beside it."""
        for change, reason in changes:
            changed = [runs[0] | change, *runs[1:]]
            self.assertIn(reason, " ".join(check(changed)), change)
        self.assertTrue(check([]))
        self.assertTrue(check(runs[:-1]))
        self.assertTrue(check([*runs[:-1], runs[0]]))

    def test_index_reports_must_support_their_metrics(self):
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        workload = {"runs": 2, "profiles": [10, 100], "queries_per_profile": 5}
        runs = [
            {"run": run, "events": events, "replaced": 1, "removed": 2, "indexed": events - 2, "mismatches": 0,
             "queries": 5, "rebuild_seconds": 0.5, "first": times, "warm": times}
            for run in range(2) for events in (100, 10)
        ]
        metrics = {"index_runs": 2, "largest_profile_events": 100, "rebuild_mismatches": 0, "rebuild_seconds": 0.5, "query_p95_ms": 2.0}
        check = lambda runs, metrics=metrics: verify.check_index(workload, runs, metrics)
        self.assertEqual(check(runs), [])
        self.rejects(check, runs, (
            ({"mismatches": 1}, "rebuild_mismatches does not match"),
            ({"indexed": 97}, "every event"),
            ({"queries": 4}, "whole workload"),
            ({"replaced": 0}, "whole workload"),
            ({"rebuild_seconds": 0.0}, "unusable"),
            ({"rebuild_seconds": 0.6}, "rebuild_seconds does not match"),
            ({"warm": times | {"p95": 2.5}}, "query_p95_ms does not match"),
            ({"warm": times | {"p95": 9.0}}, "contradictory"),
            ({"warm": times | {"p99": None}}, "unusable"),
        ))
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))

    def test_copy_reports_must_support_their_metrics(self):
        workload = {
            "copied_scopes": [200, 10], "smallest_copy": 100, "shapes": ["apart", "close"],
            "runs_per_shape": 1, "queries_per_scope": 20, "checked_one_in": 10, "graph_widths": [50],
        }
        times = lambda p95: {"p50": 1.0, "p95": p95, "p99": 9.0}
        group = lambda vectors: {
            "vectors": vectors, "queries": 20, "checked": 2, "mismatches": 0, "wrong": 0, "declined": 0,
            "answered": 20 if vectors >= 100 else 0,
            "first_ms": 8.0, "with": times(2.0), "without": times(5.0),
        }
        runs = [
            {"run": 0, "shape": shape, "groups": [group(200), group(10)], "copied_bytes": 5, "peak_rss_kib": 1024}
            for shape in ("apart", "close")
        ]
        graph = {"build_seconds": 1.0, "points": [{"width": 50, "recall_at_10": 0.9, "search": times(1.0)}]}
        graphs = [graph | {"shape": shape, "vectors": size} for shape in ("apart", "close") for size in (200, 10)]
        metrics = {
            "copy_runs": 2, "copy_largest_scope": 200, "copy_mismatches": 0, "copy_query_p95_ms": 2.0, "copy_slower_groups": 0,
            "copy_first_search_ms": 8.0, "copy_declined_share": 0.0, "copy_peak_rss_mib": 1.0,
        }
        check = lambda runs, graphs=graphs, metrics=metrics: verify.check_copies(workload, runs, graphs, metrics)
        self.assertEqual(check(runs), [])
        for name in metrics:
            self.assertTrue(check(runs, metrics=metrics | {name: metrics[name] + 1}), name)
        self.assertTrue(check(runs[:1]))
        self.assertTrue(check(runs, graphs[:3]))
        self.assertTrue(check(runs, [graphs[0] | {"points": []}, *graphs[1:]]))
        self.assertTrue(check(runs, [graphs[0] | {"build_seconds": None}, *graphs[1:]]))
        for change, problem in (
            ({"vectors": 199}, "workload"),
            ({"queries": 19}, "every query"),
            ({"checked": 1}, "every query"),
            ({"mismatches": 1}, "copy_mismatches"),
            ({"wrong": 1}, "copy_mismatches"),
            ({"wrong": -1}, "unusable count"),
            ({"declined": 2, "answered": 18}, "copy_declined_share"),
            ({"answered": 0}, "did not use the copies"),
            ({"with": times(5.0)}, "copy_query_p95_ms"),
            ({"with": times(-1.0)}, "unusable time"),
            ({"with": times(0.5)}, "contradictory times"),
            ({"without": times(10.0)}, "contradictory times"),
            ({"first_ms": 9.0}, "copy_first_search_ms"),
        ):
            changed = runs[0] | {"groups": [group(200) | change, group(10)]}
            with self.subTest(change):
                self.assertIn(problem, check([changed, runs[1]])[0])

    def test_container_starts_must_support_their_metrics(self):
        workload = {"container_starts": 2}
        starts = [{"ready_ms": 5.0, "idle_rss_mib": 20.0}, {"ready_ms": 7.0, "idle_rss_mib": 19.0}]
        metrics = {"container_starts": 2, "container_ready_ms": 7.0, "container_idle_rss_mib": 20.0}
        self.assertEqual(verify.check_containers(workload, starts, metrics), [])
        for name in metrics:
            self.assertTrue(verify.check_containers(workload, starts, metrics | {name: 1}), name)
        self.assertTrue(verify.check_containers(workload, starts[:1], metrics))
        self.assertTrue(verify.check_containers(workload, [starts[0], starts[1] | {"ready_ms": 0}], metrics))

    def test_scale_reports_must_support_their_metrics(self):
        workload = {
            "index_builds": 2, "scale_events": 100, "queries_per_build": 5, "steady_seconds": 10,
            "steady_requests_per_second": 25, "burst_seconds": 5, "burst_requests_per_second": 50, "cold_starts": 2,
        }
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        builds = [
            {"run": run, "events": 100, "replaced": 1, "removed": 2, "indexed": 98, "mismatches": 0, "queries": 5,
             "rebuild_seconds": 0.5, "first": times, "warm": times}
            for run in range(2)
        ]
        kind = lambda count, time: {"count": count, "times": dict.fromkeys(times, time), "all_ms": [time] * count}
        load = {
            "seconds": 10, "requests_per_second": 25, "recall": kind(180, 2.0), "batch": kind(20, 4.0),
            "capture": kind(50, 1.0), "visible": kind(5, 600.0), "failed": 0, "never_visible": 0, "unauthorized": 0, "results": 900,
            "server_cpu_s": 0.5,
        }
        burst = load | {"seconds": 5, "requests_per_second": 50}
        start = lambda seconds: {"searchable_s": seconds, "first": kind(100, 9.0), "unauthorized": 0}
        scale = {
            "events": 100, "steady": load, "burst": burst, "starts": [start(0.5), start(0.7)],
            "captured": 100, "lost": 0, "looked_for": 10, "wrongly_found": 0, "store_bytes_before": 9,
            "store_bytes_after": 10, "peak_rss_kib": 2048,
        }
        metrics = {
            "scale_events": 100, "index_builds": 2, "rebuild_mismatches": 0, "rebuild_seconds": 0.5, "query_p95_ms": 2.0,
            "recall_p95_ms": 2.0, "batch_p95_ms": 4.0, "recall_p99_ms": 4.0, "burst_p99_ms": 4.0, "capture_p95_ms": 1.0,
            "visible_p95_ms": 600.0, "failed_requests": 0, "unauthorized_results": 0, "lost_events": 0,
            "wrongly_found": 0, "cold_start_s": 0.7, "scale_peak_rss_mib": 2.0,
        }
        check = lambda scales, metrics=metrics, builds=builds: verify.check_scale(workload, builds, scales, metrics)
        self.assertEqual(check([scale]), [])
        for name in metrics:
            self.assertTrue(check([scale], metrics | {name: metrics[name] + 1}), name)
        self.assertTrue(check([]))
        self.assertTrue(check([scale], builds=builds[:1]))
        for change, problem in (
            ({"events": 99}, "all events"),
            ({"steady": load | {"seconds": 9}}, "that of the workload"),
            ({"steady": load | {"recall": kind(179, 2.0)}}, "every request"),
            ({"steady": load | {"recall": kind(190, 2.0), "batch": kind(10, 4.0)}}, "another mix"),
            ({"steady": load | {"visible": kind(4, 600.0)}}, "another mix"),
            ({"steady": load | {"recall": kind(180, 2.0) | {"all_ms": [9.0] * 180}}}, "support its summary"),
            ({"steady": load | {"recall": kind(180, float("nan"))}}, "unusable times"),
            ({"steady": load | {"results": 9}}, "almost nothing"),
            ({"steady": load | {"failed": -1}}, "unusable count"),
            ({"burst": burst | {"unauthorized": 1}}, "unauthorized_results"),
            ({"burst": burst | {"server_cpu_s": 0.0}}, "unusable time"),
            ({"captured": 99}, "looked up"),
            ({"looked_for": 9}, "searched for"),
            ({"starts": [start(0.7)]}, "every start"),
            ({"starts": [start(0.7), start(0.5) | {"first": kind(99, 9.0)}]}, "not measured"),
            ({"starts": [start(0.7), start(0.5) | {"first": kind(100, None)}]}, "unusable times"),
            ({"starts": [start(0.7), start(0.5) | {"unauthorized": 1}]}, "unauthorized_results"),
            ({"starts": [start(0.7), start(0.5) | {"unauthorized": -1}]}, "not measured"),
            ({"burst": burst | {"visible": kind(5, 700.0)}}, "visible_p95_ms"),
            ({"steady": load | {"visible": kind(4, 600.0), "never_visible": 1}}, "failed_requests"),
            ({"lost": 1}, "lost_events"),
            ({"peak_rss_kib": 0}, "unusable size"),
        ):
            self.assertIn(problem, check([scale | change])[0])

    def test_visibility_reports_must_support_their_metrics(self):
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        workload = {"runs": 2, "events_per_run": 5}
        runs = [{"run": run, "events": 5, "never_visible": 0, "duplicates": 0, "capture": times, "visible": times} for run in range(2)]
        metrics = {"visibility_runs": 2, "visibility_events": 10, "visible_p95_ms": 2.0, "never_visible": 0, "duplicate_results": 0, "capture_p95_ms": 2.0}
        check = lambda runs, metrics=metrics: verify.check_visibility(workload, runs, metrics)
        self.assertEqual(check(runs), [])
        self.rejects(check, runs, (
            ({"events": 4}, "whole workload"),
            ({"never_visible": 1}, "never_visible does not match"),
            ({"duplicates": 1}, "duplicate_results does not match"),
            ({"visible": times | {"p95": 2.5}}, "visible_p95_ms does not match"),
        ))
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))

    def test_recall_reports_must_support_their_metrics(self):
        workload = {"runs": 2, "events": 9, "recalls_per_second": 4, "writes_per_second": 1}
        times = {"p50": 2.0, "p95": 4.0, "p99": 4.0}
        runs = [
            {"run": run, "events": 9, "recalls": 4, "captures": 1, "errors": 0, "unauthorized": 0, "results": 4,
             "recall": times, "recall_ms": [4.0, 1.0, 3.0, 2.0], "capture": times}
            for run in range(2)
        ]
        starts = [{"ready_ms": 5.0, "idle_rss_mib": 6.0}]
        metrics = {
            "recall_runs": 2, "recall_requests": 8, "recall_p95_ms": 4.0, "recall_p99_ms": 4.0, "recall_errors": 0,
            "unauthorized_results": 0, "capture_p95_ms": 4.0, "container_starts": 1,
        }
        check = lambda runs, metrics=metrics, starts=starts: verify.check_recalls(workload, runs, starts, metrics)
        self.assertEqual(check(runs), [])
        self.rejects(check, runs, (
            ({"events": 8}, "the workload"),
            ({"captures": 2}, "the workload"),
            ({"recall_ms": [4.0]}, "do not support"),
            ({"recall_ms": [5.0, 1.0, 3.0, 2.0]}, "do not support"),
            ({"results": 3}, "almost nothing"),
            ({"errors": 1}, "recall_errors does not match"),
            ({"unauthorized": 1}, "unauthorized_results does not match"),
        ))
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))
        self.assertTrue(check(runs, starts=[]))
        self.assertTrue(check(runs, starts=[{"ready_ms": 0, "idle_rss_mib": 6.0}]))

    def test_batch_reports_must_support_their_metrics(self):
        mixed = [[[True, True], [False, False]], 2_000_000]
        batches = [mixed, [[[True, True]], 1_000_000]]
        metrics = {"batches": 2, "policy_mismatches": 0, "batch_check_p95_ms": 2.0}
        check = verify.check_batches
        self.assertEqual(check(batches, metrics), [])
        for given in (False, None):
            wrong = [mixed, [[[True, given]], 1_000_000]]
            self.assertIn("policy_mismatches", check(wrong, metrics)[0])
            self.assertEqual(check(wrong, metrics | {"policy_mismatches": 1}), [])
        for name in metrics:
            self.assertTrue(check(batches, metrics | {name: metrics[name] + 1}))
        self.assertIn("too few", check([], metrics)[0])
        self.assertIn("too few", check(batches[1:] * 9, metrics)[0])
        for unusable in ([[], 1], [[[True, True]] * 8, 1], [[[True, 1]], 1], [[[None, True]], 1], [[[True, True]], 0]):
            self.assertIn("unusable", check([mixed, unusable], metrics)[0])

    def test_fact_reports_must_support_their_metrics(self):
        workload = {"runs": 2, "claims": 10, "most_versions": 3, "corrections_per_second": 1, "questions_per_second": 4}
        workload |= {"scopes": 2, "clients": 3}
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        run = {
            "claims": 10, "most_versions": 3, "questions": 8, "question": times, "corrections": 2,
            "correction": times, "errors": 0, "unauthorized": 0, "peak_rss_kib": 9,
            "scopes": 2, "clients": 3, "read_back": 2,
        }
        runs = [run | {"run": number} for number in range(2)]
        changes = [[True, True, 5, 0]] * 3 + [[False, False, 5, 0]]
        metrics = {
            "oracle_changes": 4, "oracle_mismatches": 0, "fact_runs": 2, "questions": 16, "question_p95_ms": 2.0,
            "correction_p95_ms": 2.0, "fact_errors": 0, "unauthorized_results": 0,
        }
        check = lambda runs, changes, metrics=metrics: verify.check_facts(workload, runs, changes, metrics)
        self.assertEqual(check(runs, changes), [])
        for name in metrics:
            self.assertTrue(check(runs, changes, metrics | {name: metrics[name] + 1}))
        for wrong in ([True, False, 5, 0], [True, True, 5, 1]):
            self.assertIn("oracle_mismatches", check(runs, changes[1:] + [wrong])[0])
        for changed in ({"claims": 9}, {"most_versions": 2}, {"corrections": 1}, {"peak_rss_kib": 0}, {"scopes": 1}, {"clients": 4}, {"read_back": 1}):
            self.assertIn("did not measure", check([runs[0], runs[1] | changed], changes)[0])
        self.assertIn("exactly once", check(runs[:1] * 2, changes)[0])
        self.assertIn("too few", check(runs, changes[:3])[0])
        self.assertIn("too few", check(runs, [])[0])
        for unusable in ([1, True, 5, 0], [True, True, 0, 0], [True, True, 5, -1]):
            self.assertIn("unusable", check(runs, changes + [unusable])[0])

    def test_restore_reports_must_support_their_metrics(self):
        workload = {"runs": 2, "events": 10, "facts": 2, "scopes": 3, "erased": 1, "looked_for": 4}
        run = {
            "events": 10, "facts": 2, "scopes": 3, "erased": 1, "looked_for": 4, "different": 0, "wrong": 0, "returned": 0,
            "interval_h": 23.0, "backup_s": 36.0, "restore_s": 1.0, "recovery_s": 2.0, "checkpoint_bytes": 100,
            "lost": [9, 0, 9, 12], "restored": [9, 0, 9, 12], "disk": {"all": 2**20 + 250, "written": 250, "reserved": 2**20},
        }
        runs = [run | {"run": number} for number in range(2)]
        metrics = {
            "restore_runs": 2, "recovery_max_s": 2.0, "checkpoint_age_max_h": 23.01, "peak_disk_ratio_max": 2.5,
            "reserved_disk_max_mib": 1.0, "record_mismatches": 0, "erased_returned": 0,
        }
        check = lambda runs, metrics=metrics: verify.check_restores(workload, runs, metrics)
        self.assertEqual(check(runs), [])
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))
        self.rejects(check, runs, (
            ({"events": 9}, "the workload"),
            ({"facts": 1}, "the workload"),
            ({"erased": 0}, "the workload"),
            ({"lost": [10, 0, 9, 12]}, "the workload"),
            ({"looked_for": 3}, "what was restored"),
            ({"checkpoint_bytes": 0}, "what was restored"),
            ({"recovery_s": float("nan")}, "unusable time"),
            ({"recovery_s": 0.5}, "unusable time"),
            ({"restored": [9, 0]}, "unusable records"),
            ({"restored": [8, 0, 9, 12]}, "record_mismatches"),
            ({"different": 1}, "record_mismatches"),
            ({"wrong": 1}, "record_mismatches"),
            ({"returned": 1}, "erased_returned"),
            ({"disk": {"all": 0, "written": 0, "reserved": 0}}, "the disk"),
            ({"disk": {"all": 999, "written": 250, "reserved": 0}}, "the disk"),
        ))
        self.assertIn("exactly once", check(runs[:1] * 2)[0])

    def test_access_reports_must_support_their_metrics(self):
        workload = {"access_steps": 4, "rotations": 2}
        steps, rotations = [[True, True], [False, False]] * 2, [[50.5, 3, 0, 2, 0], [60, 1, 0, 1, 0]]
        metrics = {
            "access_steps": 4, "access_mismatches": 0, "rotations": 2, "refused_while_valid": 0,
            "accepted_after_withdrawal": 0, "rotation_max_ms": 60,
        }
        check = lambda steps=steps, rows=rotations, metrics=metrics: verify.check_access(workload, steps, rows, metrics)
        self.assertEqual(check(), [])
        for name in metrics:
            self.assertEqual(len(check(metrics=metrics | {name: metrics[name] + 1})), 1)
        for bad in ([[True, None]], [[True]], [[1, 1]]):
            self.assertIn("unusable step", check(steps[:3] + bad)[0])
        self.assertIn("as often", check(steps[:3])[0])
        self.assertIn("as often", check([[True, True]] * 4)[0])
        self.assertIn("access_mismatches", check(steps[:3] + [[False, True]])[0])
        self.assertIn("every rotation", check(rows=rotations[:1])[0])
        for bad in ([0, 1, 0, 1, 0], [9, 0, 0, 1, 0], [9, 1, 0, 0, 0], [9, 1, 2, 1, 0], [9, 1, 0, 1, 2], [9, 1, False, 1, 0]):
            self.assertIn("unusable rotation", check(rows=rotations[:1] + [bad])[0])
        self.assertIn("refused_while_valid", check(rows=rotations[:1] + [[60, 1, 1, 1, 0]])[0])
        self.assertIn("accepted_after_withdrawal", check(rows=rotations[:1] + [[60, 1, 0, 1, 1]])[0])

    def test_encrypted_reports_must_support_their_metrics(self):
        workload = {"silent_clients": 3, "encrypted_requests": 2}
        answers = [[12.5, True], [30, True]]
        metrics = {"silent_clients": 3, "encrypted_requests": 2, "encrypted_failed": 0, "encrypted_max_ms": 30}
        check = lambda silent=3, answers=answers, metrics=metrics: verify.check_encrypted(workload, [(silent, answers)], metrics)
        self.assertEqual(check(), [])
        for name in metrics:
            self.assertEqual(len(check(metrics=metrics | {name: metrics[name] + 1})), 1)
        for bad in (2, None, 3.0):
            self.assertIn("silent client", check(silent=bad)[0])
        half = [(3, answers[:1]), (3, answers[1:])]
        for bad in ([], half, [(3, []), (None, answers)]):
            self.assertIn("exactly one", verify.check_encrypted(workload, bad, metrics)[0])
        self.assertIn("encrypted request", check(answers=answers[:1])[0])
        for bad in ([0, True], [5, 1], [5]):
            self.assertIn("unusable answer", check(answers=answers[:1] + [bad])[0])
        self.assertIn("encrypted_failed", check(answers=answers[:1] + [[30, False]])[0])

    def test_key_changes_must_support_their_metrics(self):
        rows = [[250.5, True, 0], [300, True, 0]]
        metrics = {"key_changes": 2, "key_requests_refused": 0, "key_changes_not_stored": 0, "key_max_pending_ms": 300}
        check = lambda rows=rows, metrics=metrics: verify.check_key_changes({"key_changes": 2}, rows, metrics)
        self.assertEqual(check(), [])
        for name in metrics:
            self.assertEqual(len(check(metrics=metrics | {name: metrics[name] + 1})), 1)
        self.assertIn("every change", check(rows=rows[:1])[0])
        for bad in ([0, True, 0], [5, 1, 0], [5, True], [5, True, -1], [5, True, True], None):
            self.assertIn("unusable change", check(rows=rows[:1] + [bad])[0])
        self.assertIn("key_requests_refused", check(rows=rows[:1] + [[300, True, 1]])[0])
        self.assertIn("key_changes_not_stored", check(rows=rows[:1] + [[300, False, 0]])[0])

    def test_lifecycle_reports_must_support_their_metrics(self):
        workload = {"lifecycle_cycles": 2, "events_before": 5}
        row = {
            "restart_ms": 9.5, "resize_ms": 20, "rollback_ms": 8, "upgrade_ms": 7, "export_ms": 6, "stored": 6, "lost": 0, "different": 0,
            "disk_bytes": 100, "stored_before": 5, "resent": 3, "exported": 6, "resent_once": True, "old_token_refused": True, "second_refused": True, "same_history": True,
            "same_search": True, "withdrawn_elsewhere": True,
        }
        rows = [row | {"cycle": 0}, row | {"cycle": 1, "stored_before": 6, "stored": 9, "exported": 9, "disk_bytes": 50}]
        metrics = {
            "lifecycle_cycles": 2, "lifecycle_events": 9, "lifecycle_resent": 6, "lifecycle_stored_twice": 0, "lifecycle_lost": 0, "lifecycle_different": 0,
            "lifecycle_failed_checks": 0, "lifecycle_max_downtime_ms": 20, "lifecycle_peak_disk_bytes": 100,
        }
        check = lambda rows=rows, metrics=metrics: verify.check_lifecycle(workload, rows, metrics)
        self.assertEqual(check(), [])
        for name in metrics:
            self.assertEqual(len(check(metrics=metrics | {name: metrics[name] + 1})), 1)
        self.assertIn("every cycle", check(rows[:1])[0])
        self.assertIn("in every cycle", check([rows[0], rows[1] | {"stored": 6}])[0])
        self.assertIn("in every cycle", check([rows[0], rows[1] | {"stored_before": 5}])[0])
        self.assertIn("in every cycle", check([rows[0] | {"stored_before": 4}, rows[1]])[0])
        for bad in ({"lost": -1}, {"lost": 10}, {"different": True}, {"restart_ms": 0}, {"same_history": 1}, {"more": 1}, {"stored": 9.5}, {"cycle": True}, {"resent": 0}):
            self.assertIn("unusable cycle", check([rows[0], rows[1] | bad])[0])
        for bad, name in (({"lost": 1}, "lost"), ({"exported": 10}, "stored_twice"), ({"export_ms": 70_000}, "max_downtime_ms"), ({"different": 1}, "different"), ({"second_refused": False}, "failed_checks")):
            self.assertIn(f"lifecycle_{name}", check([rows[0], rows[1] | bad])[0])

    def test_move_reports_must_support_their_metrics(self):
        workload = {"move_tenants": 2, "history": 2, "live": 8, "after": 1, "comparisons": 5, "kills": 3}
        row = {
            "kept": 9, "erased": 1, "lost": 0, "extra": 0, "twice": 0, "compared": 5, "hits": 7, "unauthorized": 0, "unknown": 0, "dropped": 0,
            "switched": True, "went_back": True, "early_refused": True, "checks_clean": True,
        }
        rows, faults = [row | {"tenant": 0}, row | {"tenant": 1}], {"failed": 4, "answers_lost": 2, "workers_died": 1, "kills": 3}
        metrics = {
            "move_tenants": 2, "move_events": 18, "move_erased": 2, "move_faults": 10, "move_comparisons": 10, "move_hits": 14, "move_lost": 0,
            "move_extra": 0, "move_unauthorized": 0, "move_unexplained": 0, "move_failed_checks": 0,
        }
        check = lambda rows=rows, faults=faults, metrics=metrics: verify.check_moves(workload, rows, faults, metrics)
        self.assertEqual(check(), [])
        for name in metrics:
            self.assertEqual(len(check(metrics=metrics | {name: metrics[name] + 1})), 1)
        self.assertIn("every tenant", check(rows[:1])[0])
        for bad in ({"failed": 0}, {"kills": 2}, {"more": 1}, {"answers_lost": True}):
            self.assertIn("kind of fault", check(faults=faults | bad)[0])
        for bad in ({"lost": -1}, {"twice": 1.5}, {"switched": 1}, {"more": 1}, {"unknown": True}):
            self.assertIn("unusable tenant", check([rows[0], rows[1] | bad])[0])
        for bad in ({"kept": 11}, {"compared": 4}):
            self.assertIn("workload", check([rows[0], rows[1] | bad])[0])
        for bad, name in (({"lost": 1}, "lost"), ({"extra": 1}, "extra"), ({"twice": 1}, "extra"), ({"unauthorized": 1}, "unauthorized"), ({"unknown": 1}, "unexplained"), ({"dropped": 1}, "unexplained"), ({"went_back": False}, "failed_checks")):
            self.assertIn(f"move_{name}", check([rows[0], rows[1] | bad])[0])

    def test_transfer_reports_must_support_their_metrics(self):
        workload = {
            "runs": 2, "events": 10, "facts": 2, "scopes": 3, "tenants": 4, "erased_first": 1, "looked_for": 4, "histories": 2,
        }
        run = {
            "events": 10, "facts": 2, "scopes": 3, "tenants": 4, "erased": 1, "looked_for": 4, "different": 0, "wrong": 0,
            "returned": 0, "export_s": 1.0, "import_s": 2.0, "index_s": 0.5, "source_bytes": 100, "export_bytes": 250,
            "source": [9, 0, 9, 13], "imported": [9, 0, 9, 13],
        }
        runs = [run | {"run": number} for number in range(2)]
        histories = [[1, 2, 3, 0, 0], [4, 5, 6, 0, 0]]
        metrics = {
            "histories": 2, "history_corrections": 5, "history_policies": 7, "history_erasures": 9, "history_mismatches": 0,
            "history_erased_returned": 0, "transfer_runs": 2, "transfer_max_s": 3.5, "export_ratio_max": 2.5,
            "record_mismatches": 0, "erased_returned": 0,
        }
        check = lambda runs, metrics=metrics, rows=histories: verify.check_transfers(workload, runs, rows, metrics)
        self.assertEqual(check(runs), [])
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))
        self.rejects(check, runs, (
            ({"events": 9}, "the workload"),
            ({"tenants": 1}, "the workload"),
            ({"erased": 0}, "the workload"),
            ({"source": [10, 0, 9, 13]}, "the workload"),
            ({"source": [9, 0, 0, 13]}, "the workload"),
            ({"source": [9, 0, 9, 12]}, "the workload"),
            ({"looked_for": 3}, "what was imported"),
            ({"export_bytes": 0}, "what was imported"),
            ({"import_s": float("nan")}, "unusable time"),
            ({"imported": [9, 0]}, "unusable records"),
            ({"imported": [8, 0, 9, 13]}, "record_mismatches"),
            ({"different": 1}, "record_mismatches"),
            ({"wrong": 1}, "record_mismatches"),
            ({"returned": 1}, "erased_returned"),
        ))
        self.assertIn("exactly once", check(runs[:1] * 2)[0])
        self.assertIn("every history", check(runs, rows=histories[:1])[0])
        self.assertIn("unusable", check(runs, rows=[[1, 2, 3, 0], histories[1]])[0])
        self.assertIn("history_mismatches", check(runs, rows=[[1, 2, 3, 1, 0], histories[1]])[0])

    def test_erasure_reports_must_support_their_metrics(self):
        workload = {
            "runs": 2, "events": 10, "facts": 2, "scopes": 3, "clients": 4, "sizes": [1, 2, 5],
            "erasures": [2, 1, 1], "captures_per_second": 1, "recalls_per_second": 4,
        }
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        group = lambda size, *each: {"size": size, "erase_ms": list(each), "complete_s": [1.5] * len(each)}
        groups = [group(1, 3.0, 4.0), group(2, 5.0), group(5, 6.0)]
        run = {
            "events": 10, "facts": 2, "scopes": 3, "clients": 4, "groups": groups, "recalls": 40, "recall": times,
            "captures": 10, "capture": times, "looked_for": 4, "visible": 0, "errors": 0, "seconds": 10.0,
            "peak_rss_kib": 9,
        }
        runs, shares = [run | {"run": number} for number in range(2)], [[5, 0], [5, 0]]
        metrics = {
            "model_changes": 10, "model_mismatches": 0, "erase_runs": 2, "erase_1_p95_ms": 4.0,
            "erase_100_p95_ms": 5.0, "erase_10000_max_ms": 6.0, "complete_10000_max_s": 1.5,
            "visible_after_erasure": 0, "erase_errors": 0, "capture_p95_ms": 2.0, "recall_p95_ms": 2.0,
        }
        check = lambda runs, metrics=metrics, shares=shares: verify.check_erasures(workload, runs, shares, metrics)
        self.assertEqual(check(runs), [])
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))
        with_last = lambda last: {"groups": groups[:2] + [last]}
        self.rejects(check, runs, (
            ({"events": 9}, "the workload"),
            ({"facts": 1}, "the workload"),
            ({"peak_rss_kib": 0}, "the workload"),
            (with_last(group(4, 6.0)), "the workload"),
            (with_last(group(5)), "every erasure"),
            (with_last(group(5, 6.0) | {"complete_s": []}), "every erasure"),
            (with_last(group(5, float("nan"))), "unusable time"),
            (with_last(group(5, 7.0)), "erase_10000_max_ms"),
            ({"seconds": 0, "recalls": 0, "captures": 0}, "unusable time"),
            ({"seconds": -10.0, "recalls": 0, "captures": 0}, "unusable time"),
            ({"recalls": 30}, "keep up its recalls"),
            ({"captures": 5}, "keep up its captures"),
            ({"looked_for": 3}, "look for"),
            ({"visible": 1}, "visible_after_erasure"),
            ({"errors": 1}, "erase_errors"),
        ))
        self.assertIn("exactly once", check(runs[:1] * 2)[0])
        self.assertIn("model_mismatches", check(runs, shares=[[5, 0], [5, 1]])[0])
        self.assertIn("model_changes", check(runs, shares=[[5, 0]])[0])
        self.assertIn("unusable", check(runs, shares=[[5, 0], [5, -1]])[0])

    def test_belief_reports_must_support_their_metrics(self):
        workload = {
            "runs": 2, "events": 10, "reviews": 4, "copied_percent": 50, "scopes": 2, "beliefs_per_scope": 1,
            "reviews_per_second": 1, "recalls_per_second": 4, "clients": 4, "seconds": 10, "policies": 3,
            "split_queries": 4,
        }
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        run = {
            "events": 10, "reviews": 4, "copies": 2, "scopes": 2, "beliefs_per_scope": 1, "clients": 4,
            "recalls": 40, "recall": times, "captures": 10, "capture": times, "stale": 0, "errors": 0, "claims": 2,
            "unsupported_claims": 0, "policies": 3, "unsupported_policies": 0, "seconds": 10.0, "peak_rss_kib": 9,
        }
        runs, shares = [run | {"run": number} for number in range(2)], [[5, 0], [5, 0]]
        # The same example as in learned.rs.
        questions = [(0, True), (0, False), (1, True), (1, False)]
        lines = [json.dumps({"workspace": group, "rejected": rejected}) for group, rejected in questions]
        frozen = "\n".join(["{}"] + lines)
        answers = [(True, False), (True, True), (True, True), (False, True)]
        decided = [{"by_events": events, "by_beliefs": beliefs} for events, beliefs in answers]
        metrics = {
            "model_changes": 10, "model_mismatches": 0, "belief_runs": 2, "belief_recall_p95_ms": 2.0,
            "capture_p95_ms": 2.0, "stale_answers": 0, "belief_errors": 0, "unsupported_claims": 0,
            "unsupported_policies": 0, "split_queries": 4, "model_calls": 0, "repeated_rejection_change_upper": -1 / 3,
            "wrongly_avoided_change_upper": -0.5 + 1.96 * 0.5,
        }
        check = lambda runs, metrics=metrics, shares=shares, decided=decided: verify.check_beliefs(
            workload, runs, decided, frozen, shares, metrics
        )
        self.assertEqual(check(runs), [])
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))
        self.rejects(check, runs, (
            ({"events": 9}, "the workload"),
            ({"clients": 1}, "the workload"),
            ({"policies": 2}, "the workload"),
            ({"copies": 1}, "the workload"),
            ({"peak_rss_kib": 0}, "the workload"),
            ({"claims": 1}, "check its beliefs"),
            ({"seconds": 5.0}, "too short"),
            ({"seconds": float("nan")}, "too short"),
            ({"recalls": 30}, "keep up its recalls"),
            ({"captures": 5}, "keep up its captures"),
            ({"stale": 1}, "stale_answers"),
            ({"errors": 1}, "belief_errors"),
            ({"unsupported_claims": 1}, "unsupported_claims"),
            ({"unsupported_policies": 1}, "unsupported_policies"),
        ))
        self.assertIn("exactly once", check(runs[:1] * 2)[0])
        self.assertIn("model_changes", check(runs, shares=[[5, 0]])[0])
        self.assertIn("unusable", check(runs, shares=[[5, 0], [5, -1]])[0])
        self.assertIn("each question", check(runs, decided=decided[1:])[0])
        self.assertIn("unusable decision", check(runs, decided=decided[1:] + [{"by_events": 1, "by_beliefs": True}])[0])
        avoided = [each | {"by_beliefs": False} for each in decided]
        self.assertIn("that was proposed", check(runs, decided=avoided)[0])
        flipped = decided[:3] + [{"by_events": True, "by_beliefs": True}]
        self.assertIn("wrongly_avoided", check(runs, decided=flipped)[-1])

    def test_suggestion_reports_must_support_their_metrics(self):
        answers = [[3, 2, 0, 0], [0, 0, 0, 0], [4, 2, 0, 0]]
        metrics = {"answers": 3, "answer_mismatches": 0, "unsupported_suggestions": 0}
        check = lambda answers, metrics=metrics: verify.check_suggestions({"answers": 3}, answers, metrics)
        self.assertEqual(check(answers), [])
        for name in metrics:
            self.assertIn(name, check(answers, metrics | {name: metrics[name] + 1})[0])
        for last, problem in (
            ([4, 2, 1, 0], "answer_mismatches"),
            ([4, 2, 0, 1], "unsupported_suggestions"),
            ([4, 2, -1, 0], "unusable answer"),
            ([4, 5, 0, 0], "unusable answer"),
            ([20, 9, 0, 0], "unusable answer"),
            ([4, 2, 0, 3], "unusable answer"),
            ([4, 2, False, 0], "unusable answer"),
            ([5000, 1, 0, 0], "the workload"),
            ([4, 0, 0], "unusable answer"),
        ):
            self.assertIn(problem, check(answers[:2] + [last])[0])
        self.assertIn("the workload", check(answers[:2])[0])
        self.assertIn("the workload", check([[3, 3, 0, 0]] * 3)[0])
        self.assertIn("the workload", check([[3, 0, 0, 0]] * 3)[0])

    def test_eval_reports_must_support_their_metrics(self):
        workload = {"backends": ["lexical"], "controls": ["full-history", "no-memory"], "questions": 7}
        kinds = [(kind, False) for kind in verify.QUESTION_TYPES] + [("multi-session", True)]
        first = kinds[0][0]
        rows = [
            [backend, number, kind, none, found, found or none]
            for backend in ("lexical", "full-history", "no-memory") for number, (kind, none) in enumerate(kinds)
            for found in [not none and (backend == "full-history" or (backend, kind) == ("lexical", first))]
        ]
        metrics = {
            "eval_questions": 7, "eval_backends": 1, "eval_missing": 0, "eval_label_mismatches": 0,
            "eval_missed_evidence": 5, "eval_no_memory_correct": 0, "eval_full_history_accuracy": 1.0,
        }
        check = lambda rows, metrics=metrics: verify.check_evals(workload, rows, metrics)
        self.assertEqual(check(rows), [])
        for name in metrics:
            self.assertIn(name, check(rows, metrics | {name: metrics[name] + 1})[0])
        self.assertIn("eval_label_mismatches", check([rows[0][:5] + [False], *rows[1:]])[0])
        self.assertIn("eval_no_memory_correct", "".join(check(rows[:14] + [["no-memory", 0, first, False, True, True]] + rows[15:])))
        self.assertIn("each question", check(rows[1:])[0])
        self.assertIn("each question", check(rows + rows[:1])[0])
        self.assertIn("unusable answer", check([rows[0][:5] + [1], *rows[1:]])[0])
        # One twice and another of its type not at all.
        double = [[backend, 0 if number == 1 else number, *more] for backend, number, *more in rows]
        self.assertIn("each question", check(double)[0])
        other = [[*row[:2], "other" if row[2] == first else row[2], *row[3:]] for row in rows]
        self.assertIn("each question", check(other)[0])
        answered = [[*row[:3], False, *row[4:]] for row in rows]
        self.assertIn("each question", check(answered)[0])

    def test_vector_reports_must_support_their_metrics(self):
        workload = {"runs": 2, "selectivity": ["largest", "smallest"], "queries_per_group": 5, "workspaces": 10}
        times = {"p50": 1.0, "p95": 2.0, "p99": 3.0}
        group = {"name": "largest", "vectors": 30, "queries": 5, "mismatches": 0, "search": times}
        small = group | {"name": "smallest", "vectors": 1}
        runs = [
            {"run": run, "events": 100, "dimension": 8, "peak_rss_kib": 2048, "groups": [group, small]}
            for run in range(2)
        ]
        metrics = {
            "vector_runs": 2, "vector_events": 100, "vector_dimension": 8, "exact_mismatches": 0,
            "vector_query_p95_ms": 2.0, "vector_peak_rss_mib": 2.0,
        }
        check = lambda runs, metrics=metrics: verify.check_vectors(workload, runs, metrics)
        self.assertEqual(check(runs), [])
        self.rejects(check, runs, (
            ({"events": 99}, "vector_events does not match"),
            ({"peak_rss_kib": 0}, "the workload"),
            ({"groups": [group]}, "the workload"),
            ({"groups": [group | {"queries": 4}, small]}, "the workload"),
            ({"groups": [group | {"vectors": 19}, small]}, "do not differ"),
            ({"groups": [group, small | {"vectors": 31}]}, "do not differ"),
            ({"groups": [group, small | {"vectors": 11}]}, "do not add up"),
            ({"groups": [group | {"vectors": 101}, small]}, "do not add up"),
            ({"groups": [group, small | {"mismatches": 1}]}, "exact_mismatches does not match"),
            ({"groups": [group | {"search": times | {"p95": 9.0}}, small]}, "contradictory"),
        ))
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))

    def test_hybrid_reports_must_support_their_metrics(self):
        workload = {
            "runs": 2, "events": 9, "recalls_per_second": 4, "batches_per_second": 1, "writes_per_second": 1,
            "provider_delay_ms": 100,
        }
        times = {"p50": 102.0, "p95": 104.0, "p99": 104.0}
        runs = [
            {"run": run, "events": 9, "recalls": 4, "batches": 1, "captures": 1, "errors": 0, "unauthorized": 0,
             "results": 5, "recall": times, "recall_ms": [104.0, 101.0, 103.0, 102.0],
             "batch": {"p50": 110.0, "p95": 110.0, "p99": 110.0}, "batch_ms": [110.0],
             "capture": {"p50": 1.0, "p95": 2.0, "p99": 3.0}}
            for run in range(2)
        ]
        same = {"text": 0.5, "hybrid": 0.5, "meaningless": 0.0}
        frozen = verify.text_recalls("\n".join(
            json.dumps({"kind": kind, "relevant": [1, 2], "found": [3, 2]})
            for kind in ("reference", "same_word", "other_word")
        ))
        quality = {
            "lexical_changes": 0,
            "queries": [same | {"kind": kind} for kind in ("reference", "same_word", "other_word")],
        }
        metrics = {
            "hybrid_runs": 2, "hybrid_requests": 8, "hybrid_p95_ms": 104.0, "hybrid_p99_ms": 110.0,
            "batch_p95_ms": 110.0, "hybrid_errors": 0, "unauthorized_results": 0, "capture_p95_ms": 2.0,
            "frozen_queries": 3, "lexical_changes": 0, "recall_at_10_difference_lower": 0.0,
        }
        check = lambda runs, metrics=metrics, quality=quality: verify.check_hybrid(workload, runs, quality, frozen, metrics)
        self.assertEqual(check(runs), [])
        self.rejects(check, runs, (
            ({"events": 8}, "the workload"),
            ({"captures": 2}, "the workload"),
            ({"batches": 2}, "the workload"),
            ({"recall_ms": [104.0]}, "do not support"),
            ({"batch_ms": [111.0]}, "do not support"),
            ({"recall_ms": [104.0, 99.0, 103.0, 102.0]}, "waited for the provider"),
            ({"results": 4}, "almost nothing"),
            ({"errors": 1}, "hybrid_errors does not match"),
            ({"unauthorized": 1}, "unauthorized_results does not match"),
        ))
        for name in metrics:
            self.assertTrue(check(runs, metrics | {name: metrics[name] + 1}))
        queries = quality["queries"]
        for changed, reason in (
            ({"lexical_changes": 1}, "lexical_changes does not match"),
            ({"queries": queries[:2]}, "every kind"),
            ({"queries": [*queries[:2], queries[2] | {"hybrid": 1.5}]}, "unusable"),
            ({"queries": [*queries[:2], queries[2] | {"text": 0.0}]}, "the frozen results"),
            ({"queries": [*queries[:2], queries[2] | {"hybrid": 0.0}]}, "difference_lower does not match"),
        ):
            self.assertIn(reason, " ".join(check(runs, quality=quality | changed)))

    def test_a_report_of_a_failed_run_cannot_pass(self):
        for error, accepted in ((None, True), ("server hung at startup", False)):
            self.git("reset", "-q", "--hard", self.base)
            raw = json.dumps({"metrics": {"p95_ms": 5}, "error": error})
            self.add_evidence({"raw-metrics.json": raw})
            self.assertEqual("the run failed" not in " ".join(verify.check_evidence("HEAD")), accepted)

    def test_paced_runs_cannot_be_faster_than_their_rate(self):
        metrics = {
            "reference_p95_ms": 3.0,
            "reference_requests": 100,
            "sweep_measurements": 15,
            "runs": 3,
        }
        # 100 requests at 5 per second take at least 99 / 5 seconds.
        for speed, accepted in ((5.05, True), (5.06, False), (100.0, False)):
            sweep = self.sweep()
            sweep[0] |= {"attempts_per_second": speed, "logical_events_per_second": speed}
            errors = " ".join(verify.check_sweep(SWEEP, sweep, metrics))
            self.assertEqual("faster than the paced load" not in errors, accepted, speed)
            self.assertEqual(errors == "", accepted, errors)

    def test_sweep_measurements_must_not_contradict_each_other(self):
        metrics = {
            "reference_p95_ms": 3.0,
            "reference_requests": 100,
            "sweep_measurements": 15,
            "runs": 3,
        }
        # Index 1 repeats no requests, and index 2 repeats half of them.
        for index, name, value in (
            (1, "p50_ms", 2.5),
            (1, "p99_ms", 1.5),
            (1, "logical_events_per_second", 110.0),
            (2, "logical_events_per_second", 100.0),
        ):
            wrong = self.sweep()
            wrong[index][name] = value
            errors = " ".join(verify.check_sweep(SWEEP, wrong, metrics))
            self.assertIn("contradictory", errors, (index, name))

    def test_clean_installs_must_each_support_the_summary(self):
        def install(run, **changes):
            figures = {"startup_ms": 100.0, "restart_ms": 90.0, "idle_rss_mib": 30.0, "binary_bytes": 9}
            return {"run": run, "error": None, "networks": ["lo"]} | figures | changes

        def check(installs, **changes):
            summary = {
                "clean_install_failures": 0,
                "clean_install_runs": 3,
                "restarts": 3,
                "startup_ms": 120.0,
                "idle_rss_mib": 31.0,
                "binary_bytes": 9,
            }
            workload = {"clean_installs": 3, "network_after_dependency_fetch": False}
            return verify.check_installs(workload, installs, summary | changes)

        installs = [install(0, restart_ms=120.0), install(1, idle_rss_mib=31.0), install(2)]
        self.assertEqual(check(installs), [])
        self.assertTrue(check([]))
        self.assertTrue(check(installs[:2]))
        self.assertTrue(check([*installs[:2], install(1)]))
        self.assertTrue(check([*installs[:2], install(2, error="build failed")]))
        for networks in ([], ["eth0", "lo"]):
            self.assertIn("network", check([*installs[:2], install(2, networks=networks)])[0])
        self.assertTrue(check(installs, startup_ms=100.0))
        self.assertTrue(check(installs, idle_rss_mib=30.0))
        self.assertTrue(check(installs, restarts=4))
        for name in ("startup_ms", "restart_ms", "idle_rss_mib", "binary_bytes"):
            for value in (None, 0, -1, True, "5", float("nan"), float("inf")):
                self.assertTrue(check([*installs[:2], install(2, **{name: value})]), (name, value))

    @unittest.skipUnless(shutil.which("bwrap"), "needs bubblewrap")
    def test_the_sandbox_has_no_network_and_hides_the_original_checkout(self):
        code = "import os, socket; print(socket.if_nameindex(), os.getcwd(), os.path.exists({!r}))"
        code = code.format(str(clean_install.CHECKOUT / "Cargo.toml"))
        folder = Path.cwd().resolve()
        command = [*clean_install.sandbox(folder), "python3", "-c", code]
        run = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(run.stdout, f"[(1, 'lo')] {folder} False\n", run.stderr)

    def test_clean_installs_ignore_compiler_wrappers(self):
        self.write("Cargo.toml", '[package]\nname = "x"\nedition = "2024"\n[workspace]\n')
        self.write("src/main.rs", "fn main() {}")
        # Any use of these missing programs fails the build.
        names = ("rustc-wrapper", "rustc-workspace-wrapper")
        self.write(".cargo/config.toml", "[build]\n" + "".join(f'{n} = "/none"\n' for n in names))
        inherited = {"RUSTC_WRAPPER": "/none", "CARGO_BUILD_RUSTC_WRAPPER": "/none", "X_API_KEY": "x"}
        with unittest.mock.patch.dict(os.environ, inherited):
            env = clean_install.clean_environment()
        self.assertNotIn("X_API_KEY", env)
        subprocess.run(["cargo", "check", "-q"], env=env, check=True)
        broken = subprocess.run(["cargo", "check", "-q"], capture_output=True)
        self.assertNotEqual(broken.returncode, 0)

    def test_regressions_against_the_accepted_baseline_block(self):
        def check(changes=None, commit="old"):
            results = [result | {n: result[n] * f for n, f in (changes or {}).items()} for result in self.sweep()]
            report = {"results": results, "baseline_commit": commit, "baseline_results": self.sweep()}
            return verify.check_regression(SWEEP, [report], results, "old")

        self.assertEqual(check(), [])
        self.assertEqual(check({"p95_ms": 1.09, "attempts_per_second": 0.96}), [])
        self.assertIn("no paired", check(commit="other")[0])
        for name, factor in (
            ("p95_ms", 1.11),
            ("peak_rss_kib", 1.11),
            ("attempts_per_second", 0.94),
            ("logical_events_per_second", 0.94),
        ):
            self.assertIn(f"{name} regressed", check({name: factor})[0])

    def test_baseline_runs_must_be_paired_within_one_report(self):
        def check(*reports):
            results = [result for report in reports for result in report["results"]]
            return " ".join(verify.check_regression(SWEEP, list(reports), results, "old"))

        def report(results, baseline, commit="old"):
            return {"results": results, "baseline_commit": commit, "baseline_results": baseline}

        sweep = self.sweep()
        self.assertEqual(check(report(sweep, sweep)), "")
        self.assertEqual(check(report(sweep[:5], sweep[:5]), report(sweep[5:], sweep[5:])), "")
        # Measured apart, whether in separate reports or in swapped halves.
        self.assertIn("not paired", check(report(sweep, [], None), report([], sweep)))
        self.assertIn("not paired", check(report(sweep[:5], sweep[5:]), report(sweep[5:], sweep[:5])))
        # Paired runs must also carry the same load.
        lighter = self.sweep()
        lighter[0]["variant"]["requests"] = 200
        self.assertIn("not paired", check(report(sweep, lighter)))

    def test_evidence_for_other_inputs_is_refused_without_reading_history(self):
        self.add_evidence()
        self.write("code.rs", "two")
        self.commit()
        with unittest.mock.patch.object(verify, "check_tested_commit") as history:
            errors = verify.check_evidence("HEAD", merged=True)
        self.assertIn("different inputs", errors[0])
        history.assert_not_called()

    def test_the_newest_accepted_evidence_is_the_baseline(self):
        self.assertIsNone(verify.accepted_baseline("HEAD", "V1"))
        self.add_evidence()
        self.write("code.rs", "two")
        newest = self.commit()
        self.add_evidence()
        self.write("code.rs", "three")
        self.commit()
        self.add_evidence(decision="FAIL")
        self.assertEqual(verify.accepted_baseline("HEAD", "V1"), newest)

    def test_evidence_edited_after_testing_blocks_even_on_the_same_branch(self):
        folder = self.add_evidence(decision="FAIL")
        good = Path(f"{folder}/manifest.json").read_text().replace("FAIL", "PASS")
        self.write(f"{folder}/manifest.json", good)
        self.commit()
        self.assertIn("edited or deleted", verify.check_evidence("HEAD")[0])

    def test_after_a_revert_the_restored_inputs_are_the_baseline(self):
        first = self.git("rev-parse", "HEAD")
        self.add_evidence()
        self.write("code.rs", "two")
        second = self.commit()
        self.add_evidence()
        self.assertEqual(verify.accepted_baseline("HEAD", "V1"), second)
        self.write("code.rs", "one")
        self.commit()
        self.assertEqual(verify.accepted_baseline("HEAD", "V1"), first)

    def test_the_latest_of_several_results_for_the_same_inputs_is_the_baseline(self):
        # Repeated, so an order based on commit hashes cannot pass by luck.
        for _ in range(8):
            tested = self.git("rev-parse", "HEAD")
            self.add_evidence()
            self.assertEqual(verify.accepted_baseline("HEAD", "V1"), tested)

    def test_edited_evidence_for_an_intermediate_revision_blocks(self):
        folder = self.add_evidence(decision="FAIL")
        good = Path(f"{folder}/manifest.json").read_text().replace("FAIL", "PASS")
        self.write(f"{folder}/manifest.json", good)
        self.commit()
        self.write("code.rs", "two")
        self.commit()
        self.add_evidence()
        self.assertIn("edited or deleted", " ".join(verify.check_evidence("HEAD", self.base)))

    def test_new_results_are_compared_with_the_accepted_baseline(self):
        self.add_evidence()
        published = self.git("rev-parse", "HEAD")
        self.write("code.rs", "two")
        self.commit()
        self.add_evidence()
        seen = []

        def record(ref, folder, names, workload, metrics, baseline):
            seen.append(baseline)
            return []

        with unittest.mock.patch.object(verify, "check_raw", record):
            verify.check_new_results("HEAD", verify.tree("HEAD"), verify.tree(published), published)
        self.assertEqual(seen, [verify.accepted_baseline(published, "V1")])
        self.assertIsNotNone(seen[0])

    def test_passing_evidence_waits_for_its_own_phase(self):
        self.write("verification/steps.toml", STEPS.format(1) + STEP_2)
        self.commit()
        folder = self.add_evidence()
        self.assertEqual(verify.check_evidence("HEAD", self.base), [])
        # Merged early, V2's result would match no accepted inputs later on.
        for step in ("V2", "V9"):
            moved = Path(folder.replace("V1", step))
            moved.parent.mkdir(parents=True)
            self.git("mv", folder, str(moved))
            self.commit()
            errors = " ".join(verify.check_new_results("HEAD", verify.tree("HEAD"), {}, None))
            self.assertIn(f"{step} is not open", errors)
            self.git("reset", "-q", "--hard", "HEAD~1")

    def test_a_result_for_an_intermediate_revision_is_not_the_baseline(self):
        self.git("switch", "-q", "-c", "work")
        self.write("code.rs", "intermediate")
        first = self.commit()
        self.add_evidence()
        self.write("code.rs", "final")
        final = self.commit()
        self.add_evidence()
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--squash", "work")
        self.commit()
        self.assertNotEqual(first, final)
        self.assertEqual(verify.accepted_baseline("HEAD", "V1"), final)

    def test_provenance_needs_a_clean_checkout(self):
        self.assertEqual(verify.provenance(), verify.input_digest("HEAD"))
        self.write("code.rs", "edited")
        self.assertEqual(verify.provenance(), "uncommitted")

    def test_a_metric_reported_twice_blocks(self):
        self.add_evidence({"raw-other.json": '{"metrics": {"p95_ms": 50}}'})
        self.assertIn("more than once", " ".join(verify.check_evidence("HEAD")))

    def test_a_fault_reported_twice_blocks_in_each_order(self):
        for first, second in ((400, 4), (4, 400)):
            reports = [json.dumps({"metrics": {}, "move_faults": {"failed": count}}) for count in (first, second)]
            with unittest.mock.patch.object(verify, "show", lambda ref, path: reports[int(path[-1])]):
                errors = verify.check_raw("HEAD", "x", ["0", "1"], {}, {}, None)
            self.assertEqual(errors, ["faults reported more than once: failed"])

    def test_faults_that_are_not_a_table_block(self):
        for faults in ("null", '["failed"]', "4"):
            self.git("reset", "-q", "--hard", self.base)
            self.add_evidence({"raw-other.json": f'{{"metrics": {{}}, "move_faults": {faults}}}'})
            self.assertIn("unusable artifacts", " ".join(verify.check_evidence("HEAD")))

    def test_inputs_changed_and_reverted_after_testing_block(self):
        self.add_evidence()
        self.write("code.rs", "two")
        self.commit()
        self.write("code.rs", "one")
        self.commit()
        self.assertIn("changed more than evidence", verify.check_evidence("HEAD")[0])

    def test_published_evidence_still_applies_after_a_change_is_reverted(self):
        self.add_evidence()
        published = self.git("rev-parse", "HEAD")
        self.write("code.rs", "two")
        self.commit()
        self.assertNotEqual(verify.check_evidence("HEAD", published), [])
        self.write("code.rs", "one")
        self.commit()
        self.assertEqual(verify.check_evidence("HEAD", published), [])

    def test_intermediate_evidence_is_judged_by_the_requirements_it_was_tested_on(self):
        self.add_evidence()
        self.write("verification/V1/cases.md", "| V1-01 |\n| V1-02 |\n| V1-03 |\n")
        self.commit()
        both = " ".join(verify.check_evidence("HEAD", self.base))
        self.assertNotIn("invalid new evidence", both)
        self.assertIn("BLOCKED", both)
        # The current result must still meet the current requirements.
        head = self.git("rev-parse", "HEAD")
        self.add_evidence()
        self.assertIn("V1-03", " ".join(verify.check_evidence("HEAD", self.base)))
        self.git("reset", "-q", "--hard", head)
        self.add_evidence({"tests.xml": '<testsuites><testcase name="v1_01_02_03"/></testsuites>'})
        self.assertEqual(verify.check_evidence("HEAD", self.base), [])

    def test_mode_change_is_an_input_change(self):
        before = verify.input_digest("HEAD")
        os.chmod("code.rs", 0o755)
        self.commit()
        self.assertNotEqual(before, verify.input_digest("HEAD"))

    def test_squash_commit_with_the_same_tree_still_passes(self):
        self.git("switch", "-q", "-c", "work")
        self.write("code.rs", "two")
        self.commit()
        self.add_evidence()
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--squash", "work")
        self.commit()
        self.assertEqual(verify.check_evidence("HEAD", merged=True), [])
        self.assertIn("not part of this branch", verify.check_evidence("HEAD")[0])

    def test_tested_commit_must_exist_with_the_recorded_inputs(self):
        self.write("code.rs", "two")
        self.commit()
        folder = self.add_evidence()
        for wrong, reason in ((self.base, "different inputs from"), ("main", "full commit id")):
            with self.subTest(wrong):
                moved = f"verification/V1/results/{wrong}"
                self.git("mv", folder, moved)
                manifest = json.loads(Path(f"{moved}/manifest.json").read_text())
                manifest["commit"] = wrong
                self.write(f"{moved}/manifest.json", json.dumps(manifest))
                self.commit()
                self.assertIn(reason, verify.check_evidence("HEAD")[0])
                folder = moved

    def test_only_published_evidence_may_name_a_missing_commit(self):
        self.git("switch", "-q", "-c", "work")
        self.write("code.rs", "two")
        self.commit()
        self.add_evidence()
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--squash", "work")
        self.commit()
        self.write("verification/steps.toml", STEPS.format(2) + STEP_2)
        head = self.commit()
        self.assertIn("not part of this branch", verify.check_evidence(head, self.base)[0])
        # V1 is accepted; only the new phase's step is open.
        self.assertEqual(verify.check_evidence(head, base=head), ["V2: BLOCKED, no evidence"])

    def test_closed_phases_verify_in_a_fresh_clone_without_the_squashed_commits(self):
        self.git("switch", "-q", "-c", "work")
        self.write("code.rs", "two")
        tested = self.commit()
        self.add_evidence()
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--squash", "work")
        self.commit()
        with tempfile.TemporaryDirectory() as clone:
            self.git("clone", "-q", "--single-branch", f"file://{os.getcwd()}", clone)
            os.chdir(clone)
            with self.assertRaises(subprocess.CalledProcessError):
                self.git("cat-file", "-e", tested)
            self.assertEqual(verify.check_evidence("HEAD", merged=True), [])
            base = self.git("rev-parse", "HEAD")
            self.write("verification/steps.toml", STEPS.format(2) + STEP_2)
            self.write("code.rs", "phase two")
            head = self.commit()
            self.assertEqual(verify.check_history(base, head), [])
            self.assertEqual(verify.check_evidence(head, base), ["V2: BLOCKED, no evidence"])

    def test_a_phase_advances_only_after_the_base_closed_it(self):
        def advance(steps):
            self.write("verification/steps.toml", steps)
            return verify.check_history(base, self.commit())

        base = self.base
        self.assertIn("phase 1 is not closed: V1", advance(STEPS.format(2) + STEP_2)[0])
        self.git("reset", "-q", "--hard", self.base)
        self.add_evidence()
        base = self.git("rev-parse", "HEAD")
        self.write("code.rs", "phase two")
        self.assertEqual(advance(STEPS.format(2) + STEP_2), [])
        self.assertIn("only one", advance(STEPS.format(3) + STEP_2)[0])
        # Inputs that changed on the base without new evidence are not closed.
        self.git("reset", "-q", "--hard", base)
        self.write("code.rs", "unmeasured")
        base = self.commit()
        self.assertIn("different inputs", advance(STEPS.format(2) + STEP_2)[0])

    def test_a_closed_step_meets_the_current_requirements_before_and_after_merge(self):
        self.write("verification/steps.toml", STEPS.format(2) + STEP_2)
        self.commit()
        self.add_evidence()
        self.assertEqual(verify.check_evidence("HEAD", self.base), ["V2: BLOCKED, no evidence"])
        self.write("verification/V1/cases.md", "| V1-01 |\n| V1-02 |\n| V1-03 |\n")
        self.commit()
        for merged in (False, True):
            self.assertIn("V1-03", " ".join(verify.check_evidence("HEAD", self.base, merged)))

    def test_a_phase_without_steps_blocks(self):
        self.add_evidence()
        self.write("verification/steps.toml", STEPS.format(2))
        self.assertIn("phase 2 has no steps", verify.check_evidence(self.commit()))

    def test_invalid_evidence_cannot_ride_along_with_valid_evidence(self):
        folder = self.add_evidence()
        fake = f"verification/V1/results/{'0' * 40}"
        for name, text in ARTIFACTS.items():
            self.write(f"{fake}/{name}", text)
        manifest = json.loads(Path(f"{folder}/manifest.json").read_text())
        self.write(f"{fake}/manifest.json", json.dumps(manifest | {"commit": "0" * 40}))
        self.commit()
        self.assertIn("invalid new evidence", verify.check_evidence("HEAD", self.base)[0])

    def test_recorded_failures_must_be_genuine_beside_valid_evidence(self):
        def errors(damage=None, **changes):
            self.git("reset", "-q", "--hard", self.base)
            folder = self.add_evidence(**{"decision": "FAIL", "performance": "shared"} | changes)
            if damage:
                damage(folder)
                self.git("add", "-A")
                self.git("commit", "-q", "--amend", "-m", "x")
            self.write("code.rs", "two")
            self.commit()
            self.add_evidence()
            return " ".join(verify.check_evidence("HEAD", self.base))

        self.assertEqual(errors(), "")
        self.assertIn("checksum", errors(lambda folder: self.write(f"{folder}/review.md", "x")))
        self.assertIn("files do not match", errors(lambda folder: os.remove(f"{folder}/tests.xml")))
        self.assertIn("missing artifacts", errors(files={}))

        def drop_raw_report(folder):
            manifest = json.loads(Path(f"{folder}/manifest.json").read_text())
            del manifest["files"]["raw-metrics.json"]
            os.remove(f"{folder}/raw-metrics.json")
            self.write(f"{folder}/manifest.json", json.dumps(manifest))

        self.assertIn("no raw measurement report", errors(drop_raw_report))
        self.assertIn("tested commit", errors(commit="0" * 40))
        self.assertIn("different inputs", errors(input_digest="0"))
        for malformed in ({"files": None}, {"performance": None}, {"commit": 1}):
            self.assertIn("malformed", errors(**malformed), malformed)

    def test_failed_shared_or_incomplete_evidence_blocks(self):
        for changes in ({"decision": "FAIL"}, {"performance": "shared"}, {"files": {}}):
            with self.subTest(changes):
                self.git("reset", "-q", "--hard", self.base)
                self.add_evidence(**changes)
                self.assertNotEqual(verify.check_evidence("HEAD"), [])

    def test_tampered_or_executable_evidence_blocks(self):
        folder = self.add_evidence()
        os.chmod(f"{folder}/review.md", 0o755)
        self.commit()
        self.assertIn("non-executable", verify.check_evidence("HEAD")[0])
        os.chmod(f"{folder}/review.md", 0o644)
        self.write(f"{folder}/review.md", "edited")
        self.commit()
        self.assertIn("checksum mismatch", verify.check_evidence("HEAD")[0])

    def test_published_evidence_cannot_be_edited_or_deleted(self):
        folder = self.add_evidence()
        published = self.git("rev-parse", "HEAD")
        self.write(f"{folder}/review.md", "edited")
        self.assertIn("changed or removed", verify.check_history(published, self.commit())[0])
        self.git("rm", "-q", "-r", folder)
        self.assertEqual(len(verify.check_history(published, self.commit())), len(ARTIFACTS) + 1)

    def test_the_local_check_also_protects_published_evidence(self):
        def local():
            argv = ["verify.py", "evidence", "--base", published]
            silent = open(os.devnull, "w")
            self.addCleanup(silent.close)
            with (
                unittest.mock.patch("sys.argv", argv),
                unittest.mock.patch("sys.stdout", silent),
                unittest.mock.patch("sys.stderr", silent),
            ):
                return verify.main()

        old = self.add_evidence()
        published = self.git("rev-parse", "HEAD")
        self.assertEqual(local(), 0)
        # Deleted before the new result was measured, so only the base shows it.
        self.git("rm", "-q", "-r", old)
        self.write("code.rs", "two")
        self.commit()
        self.add_evidence()
        self.assertEqual(local(), 1)

    def test_files_cannot_be_added_to_published_evidence(self):
        folder = self.add_evidence()
        published = self.git("rev-parse", "HEAD")
        self.write(f"{folder}/extra.txt", "x")
        self.assertIn("added to published", verify.check_history(published, self.commit())[0])

    def test_steps_cannot_be_removed_moved_or_added_to_a_closed_phase(self):
        def history(steps):
            self.write("verification/steps.toml", steps)
            return " ".join(verify.check_history(self.base, self.commit()))

        first = STEPS.format(1)
        self.assertEqual(history(first + STEP_2), "")
        self.assertIn("moved", history(first.replace('"V1"\nphase = 1', '"V1"\nphase = 2')))
        self.assertIn("removed", history(first.replace('"V1"', '"V9"')))
        for broken in (
            first.replace('"V1"\nphase = 1', '"V1"\nphase = 0'),
            first + STEP_2.replace("= 2", "= 1.5"),
            first + STEP_2.replace("V2", "V1"),
        ):
            with self.assertRaises(verify.GateError):
                history(broken)
        late = STEPS.format(2) + STEP_2 + STEP_2.replace("V2", "V3").replace("= 2", "= 1")
        self.assertIn("closed phase: V3", history(late))

    def test_branch_must_contain_its_base(self):
        self.git("switch", "-q", "-c", "work")
        self.write("a", "a")
        head = self.commit()
        self.git("switch", "-q", "main")
        self.write("b", "b")
        self.assertIn("not up to date", verify.check_history(self.commit(), head)[0])

    def test_sensitive_changes_use_the_base_list(self):
        self.write("scripts/verify/verify.py", "pass")
        self.write(".github/sensitive-paths", "")
        self.assertEqual(
            verify.sensitive_changes(self.base, self.commit()), ["scripts/verify/verify.py"]
        )

    def test_only_a_second_person_approving_the_head_counts(self):
        def review(login="b", state="APPROVED", commit="h", kind="User"):
            user = {"login": login, "type": kind}
            return {"user": user, "state": state, "commit_id": commit}

        def blocked(*reviews, role="write", author="write"):
            permissions = {"a": author, "b": role}
            return bool(verify.check_approval(["x"], list(reviews), permissions, "a", "h"))

        self.assertFalse(blocked(review()))
        self.assertTrue(blocked())
        self.assertTrue(blocked(review(login="a")))
        self.assertTrue(blocked(review(commit="old")))
        self.assertTrue(blocked(review(kind="Bot")))
        self.assertTrue(blocked(review(), role="read"))
        self.assertTrue(blocked(review(login="unknown")))
        self.assertTrue(blocked(review(), review(state="CHANGES_REQUESTED")))
        self.assertEqual(verify.check_approval([], [], {}, "a", "h"), [])
        # Only an administrator's own changes are exempt.
        self.assertFalse(blocked(author="admin"))
        for author in ("maintain", "read", "none", None):
            self.assertTrue(blocked(author=author), author)
        self.assertTrue(verify.check_approval(["x"], [], {}, "a", "h"))


if __name__ == "__main__":
    unittest.main()
