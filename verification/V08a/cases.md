# V08a: learning from structured reviews

Asha rejects company directories in a US payroll campaign. Three agents pass this on.

| Case | Action | Required outcome |
|---|---|---|
| V08a-00 | Make 5,000 seeded reviews, copies, changes of mind, promotions and erasures, and ask after each | Every count, decision, source and policy equals that of an independent model |
| V08a-01 | Capture one review through three agents, with different times and wording around it | One vote; all three events are named as sources |
| V08a-02 | Let a second reviewer approve | One for, one against, no decision; both are returned |
| V08a-03 | Let Asha decide differently, also with the later decision arriving first | Only the latest counts |
| V08a-04 | Narrow the campaign of a review by its ID | The wide belief loses the vote and the narrow one gets it |
| V08a-05 | Recall for US payroll, US payroll for small companies, UK payroll, suppliers, and no campaign | The lesson is returned for the first two only; the last says that others matched |
| V08a-06 | Erase one of three copies, then all | One vote stays; then the belief and its names are gone |
| V08a-07 | Erase a later decision that had replaced an earlier one, and ask before and after its purge | Both times the earlier one does not count again |
| V08a-08 | Erase reviews while others of the same belief are captured and asked about | No answer after an acknowledged erasure has a vote of it |
| V08a-09 | Crash before and after the write of a review, then send it again | The event and its vote both exist, or neither; then one vote |
| V08a-10 | Pass on a review as an agent without a reviewer, and send malformed ones | The event is stored and searchable; no vote; the reply says why |
| V08a-11 | Promote as a person, as an agent with the permission, and without each permission | Only the person with both succeeds; a denied caller cannot tell whether the belief exists |
| V08a-12 | Promote a belief that is tied, outvoted or missing | Refused; nothing is stored |
| V08a-13 | Read a promoted policy in the target scope by recall, facts and event lookup | It has the person and the reason, and no name, text, scope or ID from the reviews |
| V08a-14 | Erase some, then all reviews behind a policy | It stays; then it is gone from every answer once the erasure is acknowledged |
| V08a-15 | Repeat a promotion with its key, also after a restart; change it; send it while its reviews are erased | One policy; a changed one gets 409; no policy without a review |
| V08a-16 | Ask for beliefs and episodes in another scope and tenant, and without the permission | Denied alike, with no content or counts |
| V08a-17 | Recall events that belong to a run and a conversation, then erase some | Episodes have only events that are left, with the reviewer's own words |
| V08a-18 | Compare event and fact recall before and after adding beliefs with the same words | The same results in the same order |
| V08a-19 | Rebuild the index, and crash around its commit, while reviews arrive and are erased | The index matches a rebuild |
| V08a-20 | Open a store of phase 5 and of phase 6a that has reviews | They count after the first start, also if that is interrupted; everything else is unchanged |
| V08a-21 | Damage one vote | The others count; the answer says that something could not be read |
| V08a-22 | Give one belief more than 1,000 reviews | The answer takes bounded time and says that not all were read |
| V08a-23 | Use beliefs, episodes and promotion through the Python SDK | Values are typed; refusals can be told apart |
