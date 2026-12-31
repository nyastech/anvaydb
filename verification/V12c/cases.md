# V12c: reaching and setting up a hosted server

A service that runs AnvayDB for others needs no proxy in front of it, makes the first token itself, and repeats a call
whose answer was lost. "Refused" means that nothing changes, and that the message says why.

| Case | Action | Required outcome |
|---|---|---|
| V12c-01 | Give the server a certificate, and use it over IPv4 and IPv6, also with the Python client | Everything works as without one |
| V12c-02 | Trust another certificate, use another name, and send requests without encryption | None gets an answer to its request; the server goes on |
| V12c-03 | Start with only one of certificate and key, a missing file, one without a certificate, and the key of another | Refused, before a store is made |
| V12c-04 | 500 new clients send a request while 100 others say nothing | Each is answered with its event, and none waits for the silent ones |
| V12c-05 | As many silent clients as there are places | They are closed in time, and the next client is served |
| V12c-06 | Stop the server while clients have not finished their handshake | It ends by itself with 0, without waiting for them |
| V12c-07 | A client asks for large replies and reads none | It is closed in time, as without encryption |
| V12c-08 | `health` with and without the right certificate and name | It succeeds only with both |
| V12c-09 | Set up a new store in one step, while the server runs and while it is stopped | The actor can do exactly what was named, with the given token |
| V12c-10 | Repeat it, at once from several sides and also after a grant was withdrawn | The same answer; there is one tenant, and nothing that was withdrawn comes back |
| V12c-11 | Repeat it with another actor, token or scope, fewer or more actions, with a withdrawn token, and in a store with a tenant | Refused |
| V12c-12 | Replace the token of an actor with grants and of one without, and repeat it, also after the old one was withdrawn | Both work until the old one is withdrawn; the new one gives nothing more, and ends when the old one does unless told otherwise |
| V12c-13 | Replace an unknown or withdrawn token, or one that has ended; use a token that was used before, or repeat it after the new one ended or was withdrawn | Refused |
| V12c-14 | Look for a given token in the data directory, the log, the answers and the list, also after a malformed one | It is nowhere |
