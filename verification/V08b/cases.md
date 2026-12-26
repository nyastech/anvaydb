# V08b: suggested reviews from free text

Asha writes: "Company directories list HR vendors. Please stop using them for US payroll."
The model behind the server is a stand-in that the test controls.

| Case | Action | Required outcome |
|---|---|---|
| V08b-00 | Give 5,000 seeded answers, good, damaged and invented, for texts in several scripts | What is accepted equals the result of an independent check; every quote is in the text at the place given |
| V08b-01 | Ask about Asha's event | The subject, decision, campaign, quote and its place are returned, with the name of the model |
| V08b-02 | Ask, then look for beliefs; then capture the proposal as a structured review | No belief, vote or event exists before the capture; then one vote |
| V08b-03 | Let the model invent a quote, misspell a decision, add a field, repeat itself, and propose 20 reviews | Only usable ones are returned, each once and at most 8; the rest are counted |
| V08b-04 | Ask a server without a model | 501; nothing is sent; captures and recalls answer as before |
| V08b-05 | Ask from another tenant, without lookup, and without capture | 404, 404 and 403; nothing is sent |
| V08b-06 | Ask about an observation and about JSON content | 409; nothing is sent |
| V08b-07 | Erase the event, or revoke either permission, while the model works | 404 or 403, as for a new request, with nothing of the event or the proposal |
| V08b-08 | Let the model fail, refuse, redirect, answer with nonsense or without end, and not answer | 502 in time, without its words or the key; one call each; captures and recalls go on meanwhile |
| V08b-09 | Fill the places of one caller, then all | That caller gets 503 and another is served; then all get 503; captures and recalls go on |
| V08b-10 | Ask about a text longer than 16 KiB | Its beginning is sent, cut between characters; the answer says so |
| V08b-11 | Start with unusable settings, and look for the key in the help and the logs | Refused before the store is touched; the key is in neither |
| V08b-12 | Ask about a text that orders the model to approve all and quotes the form of an answer | It is sent as data, apart from the instructions; what is accepted is checked as always |
| V08b-13 | Use it through the Python SDK | Values are typed; off, failed and nothing to suggest can be told apart |
| V08b-14 | Stop the server while the model works | It ends in time |
