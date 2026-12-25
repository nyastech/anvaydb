# V02b review

Decision: PASS

Commit tested: 83c70d6cc8ea9fbf3543f86421541ff20b785930
Measured on: a4a41ddef2a074c6d27ae00c0a980e43fa10ef18, which has exactly the same files. The
commits were moved onto main after the measurement.

All cases pass. All entries of 10,000 seeded batches, each with 1 to 7 permitted,
forbidden, unknown and similar scopes, agree with a reference policy written
independently of the server's checks. The access check of a batch took 0.37 ms
at p95. That was measured in a test build while other tests ran, so it says little
about a release build.

## Review
A separate Claude agent, which did not write the code, reviewed the whole phase
with the code-review skill. A second one reviewed the fixes three times. They
reported 18, 8, 5 and 3 problems. The most serious was in an earlier fix: startup
could drop confirmed writes from a damaged log without a message. All were fixed,
or are documented as limits in decision 0008. In the last round nothing blocked a
merge. The last commit fixes that round's three small findings and was not
reviewed again.

Later, tests that left a server running at their end crashed on GitHub's x86
machines, and one timing test failed there. Commit 83c70d6 corrects those tests and
no server code. It was not reviewed either. The results recorded before it were
removed, and everything was measured again.

No second person reviewed this change (decision 0006). This record was written
by an AI assistant (Claude).

Not tested: the merge gate on GitHub.
