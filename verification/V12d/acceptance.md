# V12d acceptance

- All cases pass.
- The keys of the place for the ledger and of that for the mark change 100 times, and the service accepts only the newest. After each
  change of keys a change of access is made. Each is stored outside, and no request is refused.
- The slowest takes at most 5 seconds from the command until nothing is pending. The source plan sets no limit. This one shows that
  no change has to wait for a restart or for a later try.

**This uses a stand-in for S3 on the same machine.** It looks at the keys but checks no signature. Real S3 is tried in a test installation,
which needs its own approval.
