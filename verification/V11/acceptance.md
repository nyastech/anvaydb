# V11 acceptance

- All cases pass.
- A store with 100,000 events and 20,000 facts in 100 scopes is lost and restored five times. The slowest is
  back within 15 minutes, up to a search that finds everything. The source plan allows a small pilot 4 hours.
- After each restore, every event and every fact is the same as in the lost store, and so is the number of
  records. What was erased after the checkpoint is in neither.
- The newest checkpoint is at most 24 hours old: the default interval and the measured time of a backup
  together. This does not count failures or a server that is down.
- A restore, with the index that is built after it, writes at most three times the size of its checkpoint
  to the new disk. On top of that, RocksDB reserves at most 100 MiB for its log. A trial before the first
  record showed this part, which does not grow with the store. The source plan sets no limit, and only asks
  to record the most disk that was used. It is looked at every 100 ms until search finds everything, so a
  shorter or later peak is not seen.
- Whatever fails, the files of the original store stay as they were, or it opens again with all that it
  had confirmed.
- The numbers are of this machine and of folders. They say nothing about how long a real S3 service takes.
