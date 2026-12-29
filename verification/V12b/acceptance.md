# V12b acceptance

- All cases pass, with `deploy/single-host/compose.yaml` as it is.
- Five cycles, as the source plan asks. A client stores events during all of them, and sends an event again if it got no answer.
- No event that was confirmed is lost, and a server elsewhere gives the same answers about each.
- The server is away for at most a minute for each change. The source plan sets no limit. This one is for a small store: a
  backup and a copy take longer the more there is.

This is about local Docker. **It does not show that a hosted installation works.** That is a step of its own, with its own evidence.
