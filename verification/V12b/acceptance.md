# V12b acceptance

- All cases pass, with `deploy/single-host/compose.yaml` as it is.
- Five cycles, as the source plan asks. A client stores events during all of them, and sends an event again if it got no answer.
- Confirmed events are also sent again after each change, as if the answer had been lost. The export has each event once.
- No event that was confirmed is lost, and a server elsewhere gives the same answers about each.
- The server is away for at most a minute for each change, and for an export. The source plan sets no limit. This one is for a small store: a
  backup and a copy take longer the more there is.

"Another disk" is another folder on the same disk here, and the backups are in folders, not in buckets.

This is about local Docker. **It does not show that a hosted installation works.** That is a step of its own, with its own evidence.
