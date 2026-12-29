# V13b cases

"Old" is a stand-in for the service that is left, "new" is AnvayDB, or a stand-in for it in V13b-01 to V13b-14.

| Case | What is done | What has to happen |
|---|---|---|
| V13b-01 | Store an event in a transaction that fails, one that succeeds, and again with other content | It is there exactly if the transaction is, and the last is an error |
| V13b-02 | Store for a tenant without a backend, name one that is not enabled, and enable the new one later | Nothing goes to a backend that is not enabled, and later it gets all |
| V13b-03 | The new service is down, for all or for one tenant | The old one gets everything, and the watermark of the new one stays |
| V13b-04 | An answer is lost after the event was stored | It is sent again later, and is there once |
| V13b-05 | A worker dies between the request and its note | Another one goes on after the lease, and the event is there once |
| V13b-06 | The service refuses events | They hold back the watermark until they are retried, or skipped with a reason |
| V13b-07 | Add history twice, with the IDs in the old service, with two IDs for one event, without an ID, and after the erasure | It goes only to the new one, once, and an erasure reaches each ID or asks for help |
| V13b-08 | Erase before the event was sent, after a lost answer, after a refusal, one that is not known, while history adds it, and while a worker is too late | No copy is left, also not in the outbox, nothing brings it back, and what nobody can know is refused |
| V13b-09 | Remove, change and bring back events behind the outbox, erase during a check, and let a request fail | The check names each until it is solved, sends the missing one again, and undoes no erasure |
| V13b-10 | Compare while the new service or the database fails, hangs, or finds something else | The application does not wait, and no text is stored |
| V13b-11 | Hits from another tenant or scope, and an erased one | They block the switch, or stop the reads if they were served, only for this tenant, and also while the other service hangs. A hit that was erased after the answer does not |
| V13b-12 | Switch before each of the conditions holds | It is refused, with the reasons |
| V13b-13 | Go back while the old service lacks what was stored since | It is refused until the old one has it |
| V13b-14 | Leave a service that still serves reads or has erasures to do, and come back to one | It is refused, what was erased meanwhile is erased on the return, and no check from before counts |
| V13b-15 | Two tenants move to a real server at the same time, while the application stores and erases, requests fail, answers are lost, workers die, and the server is killed | Nothing is lost, stored twice or left after an erasure, in both services |
| V13b-16 | Both go on after the switch while the old service is away, and go back | The same, and going back is refused until the old one has all |
