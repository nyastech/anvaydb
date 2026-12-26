# 0011: Learning from reviews

Status: accepted for phase 6.

## A review
A review is an event of modality `feedback` whose JSON content has a `review`:

| Field | Meaning |
|---|---|
| `subject` | What was judged, such as `company directories` |
| `decision` | `approve` or `reject` |
| `campaign` | Up to 8 names with values, such as `country: US`. Without any, it holds everywhere in the scope |
| `reviewer` | Who judged. Needed unless a `user:` captured the event |
| `id` | Optional. A later review of the same reviewer with this ID replaces it |
| `decided_at` | Optional. When it was judged, or else when it was observed. It cannot be later than that |
| `reason` | Optional. The reviewer's own words, which are never changed |

- A review is read by fixed rules, without a model. One that does not follow this form
  is stored as an event as before, but counts for nothing. The reply to the capture says so,
  and why. An unknown field is refused as well: a misspelt campaign would otherwise turn a
  narrow lesson into one that holds everywhere.
- The vote is stored in the same write as its event. So a review counts as soon as it is
  acknowledged, and there is no moment in which only one of them exists. Reading a review
  takes microseconds, and other events pay nothing for it. Finding a belief by its words
  takes until the index has followed, as with events.
- Letter case and repeated spaces in the subject and campaign make no difference.
- What a model reads out of free text comes later, behind a flag and in its own change. It
  will be a suggestion that never counts as a vote.

## A belief
All reviews of one subject and campaign in one scope form a belief. It has the number of
reviewers for and against, and names the events behind each.

- **One reviewer has one vote,** however many agents copy the review. An agent that does not
  say whose review it passes on has no vote, since nobody could tell it from a copy.
- If a reviewer decides differently later, only the latest decision counts. The same holds
  for a review that replaces another by its ID, also if it moves to a narrower campaign.
- **Both sides stay visible.** A belief with votes against it is returned with them. With as
  many for as against, it has no decision.
- A recall first chooses the beliefs that match its words best, up to its limit, and then
  puts those with the clearest votes first. If votes chose them, a well-known belief that has
  little to do with the question would keep out the one that it is about.
- The score is (1 + support) / (2 + support + opposition). It only orders beliefs. It is not
  a probability.
- The server cannot check that an agent names the true reviewer. A vote therefore also shows
  who captured it, and no number of votes makes a policy by itself.
- An agent that passes on an old review should send its `decided_at`. Otherwise the review
  counts as decided when the agent observed it, and can replace a later one.
- Counts are not stored. They are computed from the votes at each question, so they cannot
  disagree with them. At most 1,000 reviews of one belief are read. Beyond that, the newest
  count and the answer says so.

## Where a belief applies
- A belief rests on events of exactly one scope and can be read only in that scope. So nobody
  sees a belief who may not see its sources.
- A recall can name its campaign. A belief applies if all of its own campaign is in that one.
  A lesson from a US payroll campaign thus applies to US payroll campaigns for small
  companies, and not to a search for suppliers.
- A recall without a campaign gets only beliefs that hold everywhere. If others matched, it
  says so. A lesson that is missing does less harm than one applied in the wrong place.

## Episodes
Events of one scope with the same label that starts with `run:` or `conversation:` form an
episode. A recall returns the episodes of the events it found: their time, the number of
events, and the beginning of their texts in order, feedback first. Nothing is summarized.

## Promotion
A lesson becomes a policy of another scope, such as the organization, only when a person
approves it.

- It takes `Recall` in the scope of the belief and the new action `Promote` in the target.
  The caller must be a `user:`. An agent is refused even with the permission.
- The person writes the statement that is published. Nothing is copied from the reviews. The
  target learns neither the scope of the belief nor its events.
- All reviews of the belief must be readable, at most 1,000, and have more votes for the
  decision than against it. A person who wants a policy without that
  can record a fact.
- In one write, the target gets an event with the statement, the person and the reason, and
  a verified fact that rests on it. It is corrected and withdrawn like any other.
- **Once all reviews behind a policy at its approval are erased, it is erased as well,** in the same write
  that hides them. While one is left, it stays. If reviewers only change their minds, it also
  stays, since a person decided it.

## Erasing a review
- Its vote is gone at once. A copy that is left keeps the vote.
- An erased review does not bring back an earlier decision that it replaced, as with facts.
  A review that is captured after the erasure counts, even if it was decided earlier.
- A belief without any review left disappears with its names.
- The erasure of a policy that goes with its reviews is not named in the reply, since the
  caller may not know the scope it was in. Its files are rewritten like those of any other.

## Stores of an earlier version
Reviews captured before are read once, at the first start. If some of them cannot be read,
answers about beliefs in their scope say so, and each later start tries again.
If reviews were erased from the scope meanwhile, one that is read only then does not count:
one of the erased may have replaced it. Its reviewer can send it again.
While the record of an erasure cannot be read, such reviews of its tenant wait.

Votes and
promotions are in a new column family, `beliefs`. Opening a store with this version adds
it, and older servers can no longer open the store. They would not erase what is in it.
