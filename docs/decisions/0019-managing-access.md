# 0019: Managing access

Status: accepted for phase 9. Tested by V02c.

Until now only the demo profile gave anyone access, so a server could not be used for real. `anvaydb access` gives,
shows and withdraws it.

## What it does
- **A grant** lets one actor do one thing in exactly one scope. **A token** says who the caller is, and nothing more. Both
  can have an end.
- The server makes the token, from 32 random bytes, and keeps only its SHA-256. It is shown once. Its prefix `anvay_`
  lets tools that look for secrets in files find it.
- The first 16 digits of that hash are its name in the list and in `revoke`. So the name of a token that has leaked can be
  worked out from it: `printf %s "$token" | sha256sum | cut -c1-16`.
- To replace a token, make a new one, give it to the application, and then withdraw the old one. Both work in between.
- A withdrawal holds for every request that begins after it. One that is under way can still end.
- A command does all of what it says or nothing. A name that does not exist is refused, since a withdrawal with a typing
  error would otherwise look like it worked. What is withdrawn already can be withdrawn again, in case an
  answer was lost. If a command was done but its answer could not be shown, it says so.
- No token is made for an actor without a grant. Its name is most likely wrong.
- Nothing is ever deleted: the list also has what was withdrawn or has ended.

- A service can set up access in one step, with a token that it made itself: 0022.

## Why not in the HTTP API
- An actor who may give access could give it to themselves. Who can read and write the data directory can do all
  that anyway, so nothing new has to be protected.
- Nobody can reach it over the network, also not by a mistake in a proxy.
- The first token needs no other token.

## How it reaches the store
- A running server has the store to itself. It listens on the socket `access.sock` in the data directory, with rights for its own
  user only, and asks the system who is on the other side. Besides that user, only root gets through.
- If no server runs, the command opens the store itself. It makes no new store.
- The path of a socket can have only about 100 bytes. With a longer one the server warns and runs without it, and access can be
  changed only while it is stopped. So can a checkpoint be asked for (0023).
- While a server starts or stops, it can have the store but no socket. The command then changes nothing and says so.
- One command grants or withdraws at most 10,000 actions in scopes, and is at most 1 MiB long.
- A server that was killed leaves `access.sock` behind, and the next one replaces it. Any other file with this name
  is kept, and the server then runs without its socket.
- Run the commands as the user of the server, or files that they make may not be readable for it. In a container that is the
  case: `docker exec <name> anvaydb access --data-dir /data list`.

## With backups
A withdrawal is in effect at once, but a restore knows it only once it is stored outside. Every answer says under
`pending` how many changes are not. Usually that is 0 again within seconds, and `list` tells. While the server is stopped, nothing
is stored outside. Without backups it is `null`.

## Limits
- Whoever may run these commands is not recorded, only what was changed and when.
- Scopes have no wildcards, so a new agent needs grants of its own. That is on purpose: access is never given for something that
  does not exist yet.
- The tenant of the demo cannot be changed, since the demo profile sets its access at each start. To go on with its data,
  export it and import it with another `--tenant`.
- **The server does not know the people behind an application.** If one token serves many of them, the application has to
  check who may see what. Signed identities for each request are not there yet.
