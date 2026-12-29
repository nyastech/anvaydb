# V02c acceptance

- All cases pass.
- 10,000 seeded changes of access and checks of it agree with a reference that is written independently of the server.
- 200 tokens are replaced one after another while four clients send requests. No valid token is refused, and no request
  that begins after a withdrawal has returned succeeds with the old one.
- Replacing one, with both commands, takes at most a second. A leaked token has to be gone at once, and a person waits
  for the command. The source plan sets no limit.

V02 has three parts. V02a and V02b cover the checks themselves.
