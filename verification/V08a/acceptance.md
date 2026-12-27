# V08a acceptance

- All cases pass.
- After 5,000 seeded reviews, copies, changes of mind, promotions and erasures, every
  answer equals that of an independent in-memory model that shares no code with the server.
- With 100,000 events in 100 scopes, 20,000 of them reviews, while 5 reviews per second are
  captured and 20 recalls per second ask for events, facts, beliefs and episodes:
  - The median of run-level p95 of a recall is at most 100 ms, and of a capture 20 ms.
  - The first answer about a belief after a review is acknowledged has its vote.
  - No request fails.
- **Does it help?** On a frozen split, lessons come from earlier campaigns and 2,000 questions
  from later ones. A fixed rule, the same for both, decides from what a recall returned
  whether to propose a subject. Recalls of events only are compared with recalls of beliefs, with
  the same number of bytes:
  - Repeated rejection rate: the share of proposed subjects whose hidden verdict is a
    rejection in such a campaign. Reviewers mostly know this verdict, but sometimes err. The upper end of the 95% interval of the change is at most 0.
  - Wrongly avoided subjects, such as directories in a search for suppliers: the upper end
    is at most one percentage point.
  - The rule also applies the campaign to events, so beliefs gain nothing from that. It counts
    what rejects and what approves the subject, and proposes it unless more rejects it.
  - Both recalls return at most 10 items. Of 4, 6, 10, 16 and 25, this gave recalls of
    events the fewest repeated rejections on the same questions, so it favours them.
  - Both rates are ratios of sums over the questions. The interval of their paired change
    treats the questions of one scope as one, since they share reviewers and events.
  - The split and the rule are committed before the code of recall, and are not changed to fit
    the result. They are synthetic, so they do not show how much real campaigns gain.
- Unsupported claims are 0: every belief that is returned has the votes that it shows, from
  events that the caller can look up.
- Unsupported policies are 0: none is made without a majority of votes, and none is left
  whose reviews are all erased.
- The inference cost is 0. This is not measured: no model is configured, and nothing here uses
  one.
- These limits were chosen before the code was written. The source plan sets the budgets of
  100 ms and 20 ms.
- Report throughput, p95 and peak memory of capture and recall against phase 6a, naming any
  change beyond the plan's regression limits. The merge gate does not check them.
- Measured on an isolated runner, or on the reserved development machine under decisions
  0004 and 0006. Otherwise this step is BLOCKED.
