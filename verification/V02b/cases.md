# V02b: scopes in a batch

"Denied" means the same entry as for a scope that does not exist, with no text,
counts, IDs or tenant details.

| Case | Action | Required outcome |
|---|---|---|
| V02b-01 | Batch of permitted, forbidden, unknown and similar-looking scopes | Permitted ones are answered; the others are denied, and look alike |
| V02b-02 | Every scope is forbidden or unknown | The same 403 as for a single recall |
| V02b-03 | Fill the forbidden scopes with matching text, then empty them | The answer does not change in any byte |
| V02b-04 | Revoke or expire one grant after the search and before delivery | That scope is denied; the others are still answered |
| V02b-05 | The caller has only `capture` or `lookup` for a scope | Denied |
| V02b-06 | Two tenants use the same scope names in a batch | Each sees only its own events |
| V02b-07 | Every scope is denied while a provider is configured | The provider receives nothing |
| V02b-08 | 10,000 seeded batches of mixed scopes | Every entry agrees with the reference policy |
