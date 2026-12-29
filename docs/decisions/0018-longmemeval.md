# 0018: The LongMemEval harness

Status: accepted for phase 8. The run with all questions needs its own approval.

## What nobody may know too early
- The file is split when it is read. What the server and the reader get has no field for the answer, the evidence, the
  question's type or its ID. Sessions and questions get random names, since the original names give the evidence away.
- All questions are answered before the first is judged. Only the second part gets the key.
- Each history has a server and an empty store of its own. The plan named a scope for each, but the demo profile gives
  access to one only. Separate stores also cannot mix.
- The question is asked only once the search has every event, and with an embedding model every vector.

## What is compared
- `lexical` finds events by words, `hybrid` also by meaning. `full-history` gives the reader everything, and
  `no-memory` nothing. The reader, its prompt and the limits are the same for all.
- **Left out: search by meaning alone, and facts made from the conversations.** The server offers neither. Nothing
  measures yet how often an outdated statement is found.

## How it is scored
- The judge's prompts, and how its reply becomes a label, are those of the official evaluator. A report is `comparable`
  only with its judge, `gpt-4o-2024-08-06`, set as there and named in every reply,
  and with exactly its file `longmemeval_s_cleaned.json`.
- A question counts as wrong if the reader refuses it but not a harmless prompt right after it, takes too long or
  answers nothing. It also does if AnvayDB refuses something of it, takes over a minute, drops the connection or ends. It
  runs on the same machine, so that is its own failure. The same holds if it does not use the vectors although the
  newest call to the embedding model for each text worked in time. Each such question is listed, and none is left out.
- **A model that is out of order stops the run**, such as one with a wrong key, too many requests or no connection. That
  says nothing about the questions, and must not become a low score. No other model takes its place. The run can go on
  later. The same holds if the embedding model never handles a text, or if it failed or was slow
  8 times in a row for a question. How often a question was asked is in `recall_tries`.
- A server that does not even start stops the run too, since nothing was asked of it yet.
- Recall and ranking quality are of whole sessions, for questions that have an answer. A session has the place of its first
  event. The official code can count a session more than once, so these two can differ a little from its figures.
- Intervals are from 10,000 random samples of the questions. Two backends are compared on the same questions.
- The judge sees a fixed random part of the answers twice, which shows how steady it is.

## Money
- Before each call, the most that it can cost is written down and must fit the limit. Its real cost replaces that
  afterwards. A call that was cut off, or failed, counts in full.
- No token is shorter than a byte, so the size of a text in bytes is more than its tokens. This makes the reserve about
  four times too high for English, and a run can stop early.
- The server sends the texts that it embeds through the harness, which counts each call in the same way, also those
  that the server repeats. Only the harness has the key.
