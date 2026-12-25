# V03b: a captured event becomes one searchable result

| Case | Action | Required outcome |
|---|---|---|
| V03b-01 | Capture text and JSON, then wait for `indexed` | Recall finds each by its words, with the original ID and observed time |
| V03b-02 | Repeat a capture from 32 clients at once, then recall | One result |
| V03b-03 | Kill the server after capture and before indexing, then restart | The event becomes `indexed` without a new request; one result |
| V03b-04 | Kill between the index commit and the visible reader, then restart | One result; status and recall agree |
| V03b-05 | Read the status at each stage | `indexed` is never reported before recall can return the event |
| V03b-06 | Retry a capture whose event is already indexed | Same ID; still one result |
