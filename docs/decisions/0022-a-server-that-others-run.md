# 0022: A server that a service runs for others

Status: accepted. Tested by V12c on one machine. **No hosted installation is tested.**

A service that runs AnvayDB for its customers had to put a proxy in front of it, read a token from the output of a command, and
run it without Docker only after a build of its own.

## Encryption
- **With `--tls-cert` and `--tls-key` the server encrypts by itself.** TLS 1.2 and 1.3, with the library that it had already for
  its own requests to others. A proxy still works, and without both options nothing changes.
- With a certificate, no request without encryption is answered. Only one of the options, or files that do not belong together,
  stop the start before a store is made or opened.
- **A handshake holds one of the places for connections, and has 10 seconds.** So clients that say nothing cannot take more than
  others can, and nobody waits for them. All other limits count for the content, as without encryption.
- A new certificate needs a restart. The files are read once, so nothing can change in between.
- The address for metrics stays without encryption. It needs no login either, so it belongs to a private address (0005).
- Clients are not asked for certificates. The token says who they are.
- `anvaydb health` checks the certificate too. An option to skip that would sooner or later be used elsewhere.

## The first access
- **`access bootstrap` makes a tenant, grants and a token in one change.** After three commands of which the second failed,
  nobody could tell what to repeat.
- **The service makes the token itself.** If the answer of a command is lost, so would be a token that the server made. The
  token is read from a file: others could see it on a command line, and no answer or message ever has it.
- It has to look like the server's own: 64 digits after `anvay_`. The server cannot tell how random they are.
- **The same again succeeds and changes nothing.** What was withdrawn since stays withdrawn. With a withdrawn token it is refused,
  as is a store that has a tenant already, and anything that differs from the first time. What was given since does not matter.
- `access replace` adds a token for the actor of another one. Both work until the old one is withdrawn. It gives no grants, so an
  actor without any can have it too. The new token ends when the old one does, unless told otherwise.
  The store keeps with a token which call made it, so that only the same call again succeeds. Earlier releases ignore that.

## The program
- Releases also have the server as a file for Linux, for amd64 and arm64 (0017). **It is taken out of the tested image,** and is not
  built again. Before the release it is started once on Ubuntu 24.04 without Docker, encrypted and with a first access.
- It needs glibc 2.38 and libstdc++, so Ubuntu 24.04, Debian 13 or later. Other systems use the image.

## Limits
- Earlier releases ignore the certificate. Going back to one ends the encryption without an error.
- There is no API for administration. A service has to be able to run a command where the server is.
- There is one certificate. The server does not choose between several by the name that a client asks for.
