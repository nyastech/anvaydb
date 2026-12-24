# V02a: identity, scope and grants

| Case | Action | Required outcome |
|---|---|---|
| V02a-01 | Two tenants use the same local scope and actor names | Records are disjoint |
| V02a-02 | Grant on `ws:a`; request `ws:ab` and `ws:a/x` | Both denied: no string-prefix or implicit descendant access |
| V02a-03 | Department member requests a restricted HR scope | Denied |
| V02a-04 | Actor header differs from the credential's actor | Denied; the header never widens identity |
| V02a-05 | Grant revoked, then the same request repeated | Denied on the next request |
| V02a-06 | Credential or grant expired, including the exact expiry instant | Denied |
| V02a-07 | Capture-only grant used for lookup, and the reverse | Denied |
| V02a-08 | HTTP capture and lookup across workspaces | Denied; body has no content, counts, IDs or tenant details |
| V02a-09 | Look up an existing foreign event and a nonexistent one | Same status and body |
| V02a-10 | Every grant change | Control sequence increases by exactly one, durably |
