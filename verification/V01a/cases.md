# V01a: build, start and restart

| Case | Action | Required outcome |
|---|---|---|
| V01a-01 | Build a clean checkout with no model key | Build succeeds with only documented prerequisites |
| V01a-02 | Start on an empty data directory | Format record is created and readiness returns 200 |
| V01a-03 | Stop and restart on the same directory | Same store identity; readiness returns 200 |
| V01a-04 | Start the demo profile without a token | Non-zero exit; data directory unchanged |
| V01a-05 | Open a store with an unknown newer format | Start is refused; existing files are not modified |
| V01a-06 | Start a second process on an open directory | Second process exits; first keeps serving |
| V01a-07 | Make the durable capture path unwritable | Readiness is not 200 and capture is not acknowledged |
| V01a-08 | Call readiness without credentials | Process status only; no tenant, scope or path details |
