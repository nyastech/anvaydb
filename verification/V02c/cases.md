# V02c: managing access

Until now only the demo profile gave anyone access. Here an operator gives, changes and withdraws it for real use, with
`anvaydb access`. "Refused" means that nothing changes, and that the message says why.

| Case | Action | Required outcome |
|---|---|---|
| V02c-01 | On a new store without the demo profile, make a tenant, a grant and a token, then use them | The actor can do exactly what was granted, in exactly that scope, and nothing before |
| V02c-02 | The same commands while the server runs, and while it is stopped | The same results; a running server needs no restart, and the change holds for the next request |
| V02c-03 | Replace a token under load: a new one, then withdraw the old one | Neither is refused while it is valid; once the withdrawal returned, no request with the old one succeeds |
| V02c-04 | Withdraw a grant, and remove an actor with all it has | The next request is refused; other actors and scopes keep their access |
| V02c-05 | Grants and tokens that end at a time | They work until then and not after; a time that has passed is refused |
| V02c-06 | Name an unknown tenant, token or grant, no tenant if there are several, a wrong scope, actor, action or time | Refused |
| V02c-07 | Several scopes and actions in one command, of which one is refused | None of them changes |
| V02c-08 | Look for a token in the data directory, the log, the list and the command line | It is printed once, by the command that made it, and is nowhere else |
| V02c-09 | Change the demo tenant | Refused; the list shows it |
| V02c-10 | Connect to the server's socket as another user, send nothing, half a command, too much and nonsense | Another user is refused; the server and later commands are not held up |
| V02c-11 | Kill the server and start it again, and start a second one on the same folder | The socket that was left does no harm; the first server keeps its own |
| V02c-12 | Repeat a withdrawal whose answer was lost | It succeeds, and nothing changes |
| V02c-13 | Give and withdraw access, back up and restore | The restored store has the access as it was last; until a change is stored outside, the commands say that it is pending |
| V02c-14 | 10,000 seeded changes and checks | Every answer agrees with a reference that uses none of this code |
