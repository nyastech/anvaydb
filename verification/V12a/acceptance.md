# V12a acceptance

- All cases pass.
- 200 random histories of captures, facts, corrections, reviews, policies, erasures and changes of access are
  exported and imported. No answer differs, and nothing erased is in a file or an answer.
- A store with 100,000 events and 20,000 facts in 100 scopes is exported and imported five times. Each time,
  both together and the index that is built after them take at most 15 minutes. The source plan sets no limit.
  This is the one that V11 has for a restore.
- After each, every event and every fact is the same as in the source, and so is the number of records.
- An export takes at most three times the size of the store. This is only to notice if it grows without need.
- The numbers are of this machine and its disk. The time to copy an export to another machine comes on top.

V12 has two parts. This one needs no other system. V12b, with Nyas, is phase 9.
