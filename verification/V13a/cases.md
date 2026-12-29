# V13a: the LongMemEval harness

It is tested with made-up conversations and stand-in models here. That shows that it measures correctly, and says nothing
about how well AnvayDB does. The run with all 500 questions costs money and needs its own approval.

| Case | Action | Required outcome |
|---|---|---|
| V13a-01 | Record all that the server and the reader get | No answer, evidence mark, question type or original ID is in it |
| V13a-02 | Ingest histories, then ask | Turns arrive in the order of their times, one store per history, and the question only once all can be found |
| V13a-03 | Score rankings and labels whose results were worked out by hand | Recall, ranking quality, accuracy, paired differences and intervals are equal to them; questions without an answer have no recall |
| V13a-04 | Let the reader time out, fail and answer nothing | Each question is still in the report, and counts as wrong |
| V13a-05 | Let the judge fail, and name another judge | The run stops without a score; another judge's score is marked as not comparable |
| V13a-06 | Set a spending limit that is too low, and stop a run between a call and its record | No call is made that could pass the limit, and the lost call counts as paid |
| V13a-07 | Continue a run, once as it was and once with a change of its settings or data | Nothing is asked twice; the changed one is refused |
| V13a-08 | Read a file with missing, repeated or contradicting fields | It is refused before anything is sent |
