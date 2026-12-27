# 0012: Suggested reviews

Status: accepted for phase 6.

Many reviews are written as plain sentences. Decision 0011 counts only structured ones. A
language model can propose how to put a sentence into that form. It can also be wrong, so
what it says is only ever a proposal.

## On demand, and never stored
- `POST /v1/events/{event_id}/suggest-reviews` asks a model about one event and returns
  its proposals. Nothing is written: no event, no vote, no belief, no copy of the answer.
- To make a proposal count, somebody captures a structured review as before, and so names
  whose it is. The server has no path from a proposal to a vote.
- **Rejected: asking about each new event in the background, and storing the answers.** It
  would cost money for events nobody asks about, and add derived data that must be found,
  shown with a warning, erased and made again for each new model.
- Asking twice pays twice, and can give two different answers.

## Off unless the operator turns it on
- Without `--suggestion-url` and `--suggestion-model`, the answer is 501
  `SUGGESTIONS_OFF`, and nothing is sent anywhere.
- One kind of endpoint is supported: the widely used `POST /chat/completions` with `model`
  and `messages`, hosted or local. Nothing else is sent, since servers differ in what else
  they accept. It has its own address, model and key, since it is
  often another service than the one for embeddings. The same rules apply: TLS unless it is
  on this machine, no redirects, and the key only from the environment
  (`ANVAY_SUGGESTION_KEY`), never logged or returned.
- **The text of the event is sent to that endpoint.** An erasure does not reach what it
  keeps.

## What is sent
- Only events of modality `feedback` with text content. Any other is refused
  with 409 `NOTHING_TO_SUGGEST`. JSON content can hold a structured review itself.
- The instructions, and the first 16 KiB of the text. Not the scope, the actor, the
  labels, the times or any other event. The answer says if the text was cut.
- The caller needs `Lookup` and `Capture` in the scope of the event: to read it, and to be
  someone who could capture the review. Without `Lookup`, the event is not found, as for any
  other request.

## What is accepted
The text can hold instructions for the model, and the model can make things up. So its
answer is data that is checked, and nothing in it is carried out.

- A proposal has a subject, a decision, a campaign and a quote. Unknown fields are
  refused.
- **The quote must be in the text that was sent, character for character.** It is returned
  with its place, counted in Unicode characters, so that a reader can compare it with the
  proposal. A quote shows where a proposal comes from, and not that it is right.
- Subject and campaign follow the rules of decision 0011, and are returned in the form in
  which they would count.
- A proposal that breaks a rule is left out. Repeated ones appear once, and at most 8 are
  returned. Of a very long list, only the first 64 are looked at. The answer says how many were left out in all.
- A model is not asked who the reviewer is, or when they decided. The person or agent that
  captures the review says so.
- An empty campaign (`{}`) proposes a lesson that holds everywhere. Whether that is meant,
  only the reader can tell. A proposal without a campaign is left out.

## While the model works
- No lock and no storage call is held. The call has 30 seconds, or up to 50 if the operator
  says so, since a request without a reply is closed after 60. It is made once and never
  repeated by the server.
- Afterwards the event is read again under the caller's access. If it was erased
  meanwhile, or access was revoked, the answer says nothing of the event or the proposals.
- At most 8 such calls run at once, and 2 for one caller. Others wait up to 5 seconds and
  then get 503 `SERVER_BUSY`. Captures and recalls do not share these places.
- If the model cannot be reached, refuses or answers with something unusable, the reply is
  502 `MODEL_FAILED`. An empty list means that the model answered and proposed nothing that
  could be used.
- Two counters in the metrics tell the operator how many calls were made and failed.

## What is not known
How good the proposals of a real model are. The tests use a stand-in that also gives wrong
and hostile answers. They show that nothing unsupported gets through and that nothing
counts by itself. Measuring a real model needs labelled reviews and a paid or local model,
and is left for the evaluation in phase 8.
