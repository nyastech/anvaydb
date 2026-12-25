# Verification

Every step commits `cases.md`, `workload.toml` and `acceptance.md` before its
code. Results go in `<step>/results/<commit>/`. A step is PASS, FAIL or BLOCKED;
missing or inconclusive evidence is BLOCKED. Every result needs all the files
below, unchanged since they were recorded, whatever its decision.

`steps.toml` lists every substep, the phase that must close it and its parent.
A parent stays open until all of its substeps pass.

`current_phase` advances one phase at a time, only when `main` already holds
accepted evidence for its own inputs, and only with steps for the new phase.

## Result files

- `tests.xml`: JUnit output. Every case in `cases.md` needs a passing test whose
  name contains its id, such as `v03a_04` or `v03a_01_04_08`. Only a test that
  checks the whole case may carry its id, or it could hide a missing one.
- `metrics.json`: `{"metrics": {name: number}}`, covering every `[[gate]]` in
  `workload.toml`.
- `raw-*.json`: each complete measurement report, including every run and variant,
  or every policy decision and frozen query. The gate recomputes the metrics from it.
- `review.md`: the review record, with a `Decision: PASS` line.
- `manifest.json`: tested commit, input digest, decision, whether performance
  was measured on an `isolated` runner, and a SHA-256 for every other file.
  Decisions 0004 and 0006 say when a reserved development machine counts.

`./bolt test`, `bench`, `clean_install` and `container` note which inputs each result came
from, and `record.py` refuses results from any other inputs or a dirty checkout.

Once a step has accepted evidence on `main`, later evidence for its sweep needs
paired runs of that commit (`BASELINE=<commit> ./bolt bench --full`), and at
most 10% higher p95, 5% lower throughput and 10% higher peak memory.

Squash merges drop tested commits from `main`. Fetch one from its pull request
with `git fetch origin pull/<number>/head`.

Timing data must come from a real disk. The benchmark and clean-install tools
refuse in-memory folders, where a synced write costs nothing, and the policy test
writes no metrics for one.

The search benchmarks fill their stores in memory, which is not measured, and
copy them to the disk before anything is timed.

`./bolt container` builds the image and needs Docker. It removes everything it
makes, except Docker's build cache.

Clean installs need `bwrap` (bubblewrap). It hides the original checkout and, once
dependencies are downloaded, cuts off the network.

## Evidence rules

- Evidence records the tested commit and a digest of the path, mode and content
  of every tracked file outside `verification/*/results/**`.
- Commits after the tested commit may only **add** regular, non-executable files
  under `verification/*/results/**`. Once published, evidence applies to any
  tree with the same input digest.
- Published evidence is append-only. A pull request that modifies, renames or
  deletes a result file already on its base branch fails. Corrections are added
  as a new result directory.
- The gate that decides a merge runs from the **base branch**, never from the
  pull request, and treats the pull request's files as data. A change to the
  verifier, workflows or ownership rules therefore cannot approve itself, and
  needs independent human approval, except as decision 0006 allows.
- The first pull request has no trusted verifier on its base branch. Its gate
  code needs independent human review before merge.
