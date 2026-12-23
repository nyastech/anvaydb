# Verification

Every step commits `cases.md`, `workload.toml` and `acceptance.md` before its
code. Results go in `<step>/results/<commit>/`. A step is PASS, FAIL or BLOCKED;
missing or inconclusive evidence is BLOCKED.

`steps.toml` lists every substep, the phase that must close it and its parent.
A parent stays open until all of its substeps pass.

## Evidence rules

- Evidence records the tested commit and a digest of the path, mode and content
  of every tracked file outside `verification/*/results/**`.
- Commits after the tested commit may only **add** regular, non-executable files
  under `verification/*/results/**`.
- Published evidence is append-only. A pull request that modifies, renames or
  deletes a result file already on its base branch fails. Corrections are added
  as a new result directory.
- The gate that decides a merge runs from the **base branch**, never from the
  pull request, and treats the pull request's files as data. A change to the
  verifier, workflows or ownership rules therefore cannot approve itself, and
  needs independent human approval.
- The first pull request has no trusted verifier on its base branch. Its gate
  code needs independent human review before merge.
