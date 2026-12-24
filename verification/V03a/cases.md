# V03a: durable, idempotent capture

"Four records" means the event, idempotency receipt, processing job and index
change. Each case reopens the store before counting them.

| Case | Action | Required outcome |
|---|---|---|
| V03a-01 | Capture text, then JSON | 202 and an event ID; lookup returns the original payload |
| V03a-02 | Repeat the identical request | Same event ID; four-record counts unchanged |
| V03a-03 | 32 clients released together with one request | One event ID; exactly one of each record |
| V03a-04 | Same key, different payload | 409 `PAYLOAD_MISMATCH`; stored state unchanged |
| V03a-05 | Kill before commit, reopen, retry | None of the four before retry; one of each after |
| V03a-06 | Kill after commit before the response, reopen, retry | Original ID; exactly one of each |
| V03a-07 | Same key in another authorized tenant | Different ID; disjoint lookups |
| V03a-08 | Empty content, both formats, malformed time, unknown modality | 4xx with a stable code; no records |
| V03a-09 | Body at the limit and one byte over | Accepted; then 413 with no records |
| V03a-10 | Same JSON with reordered object keys | Treated as the same payload |
| V03a-11 | Batch write fails | Not acknowledged; none of the four exist |
| V03a-12 | Look up an event before and after restart | Same ID, payload, labels and observed time |

V03b (one visible search hit per retried event) closes in phase 3.
