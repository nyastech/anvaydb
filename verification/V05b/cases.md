# V05b: a million events

The million events are spread over 100 workspaces of very different sizes, half of them text and half JSON. The
largest workspace has about a fifth of them. The benchmark checks these cases at full size. The tests with their
numbers check the same on small stores, so that each change is tested. There, "twice the rate" is twice as many
clients that do not wait.

| Case | Action | Required outcome |
|---|---|---|
| V05b-01 | Store the events, replace some and remove others while the index follows, then rebuild it | Both indexes have the same IDs, revisions and content |
| V05b-02 | Recall from one and from seven scopes while events are captured, first at the usual rate and then at twice that | Every request is answered, and nothing is from another workspace or tenant |
| V05b-03 | Kill the server after the load and start it again | Every event that it acknowledged is there |
| V05b-04 | Search for events captured during the load, by a word that only each of them has | Each is found once |
