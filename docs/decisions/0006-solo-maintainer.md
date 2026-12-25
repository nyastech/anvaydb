# 0006: One maintainer

Status: accepted by the project owner on 2026-12-24

The project has one developer, so nobody else can approve its pull requests.
Until a second maintainer joins:

- **The maintainer's own pull requests need no second approval**, including
  changes to access rules and to the merge gate. The gate says so in its output.
  Anyone else's changes to the paths in `.github/sensitive-paths` still need
  approval from a person with write access. A pull request counts as the
  maintainer's own only if its branch is in this repository and GitHub's record
  shows that nobody else pushed to it.
- **This ends when a second maintainer joins.** The gate cannot tell, so the
  exemption must then be removed from `scripts/verify/verify.py`.
- **A separate Claude agent reviews each phase**, using the code-review skill.
  It did not write the code. Valid findings are fixed with regression tests, and
  rejected ones are recorded with a reason. It is not an independent person,
  and review records must not claim that it is.
- **The branch rules of decision 0003 that need an approving review are not
  turned on**, as they would block every merge.

This is weaker than review by a second person: a mistake that both the author's
tools and the reviewing agent miss will reach `main`. Other gates are unchanged.
A 0.1 release still needs a clean install by someone other than the implementer.

## Benchmark machine for phases 2 and 3
The owner also allowed the development machine for phase 2 and, on 2026-12-24,
for phase 3 evidence. Decision 0004's conditions and rejection rules apply
unchanged. Later phases need a
dedicated machine or a new decision.
