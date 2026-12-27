# V11 acceptance

- All cases pass.
- A store with 100,000 events and 20,000 facts in 100 scopes is lost and restored five times. The slowest is
  back within 15 minutes, up to a search that finds everything. The source plan allows a small pilot 4 hours.
- No restore has another number of records than the lost store had at its checkpoint, less what was erased since.
- The newest checkpoint is at most 24 hours old when one is made each day.
- A restore needs at most three times the size of its checkpoint on the new disk.
- Whatever fails, the files of the original store stay as they were, or it opens again with all that it
  had confirmed.
- The numbers are of this machine and of folders. They say nothing about how long a real S3 service takes.
