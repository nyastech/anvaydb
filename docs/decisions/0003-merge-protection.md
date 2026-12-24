# 0003: Merge protection for main

Status: accepted, but waiting for a second maintainer. See decision 0006.

GitHub runs review-triggered workflows from the pull request, so a pull request
could remove the signal that makes our gate reconsider a withdrawn approval. The
approval requirement therefore does not rely on that signal alone. GitHub itself
enforces it through branch protection on `main`:

- one approving review, dismissed by new commits, with the latest push approved
  by someone other than its author
- required checks `Validation` and `anvay/verification-gate`, on an up-to-date
  branch
- the rules apply to administrators, with no force pushes or deletion

A dismissed approval or a changes-requested review then blocks the merge at
once, whatever workflows the pull request contains. The gate still checks that
sensitive changes were approved by a person with write access.
