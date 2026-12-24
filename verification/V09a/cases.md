# V09a: single-scope recall, SDK and container

"Refused" means the same answer as for a scope that does not exist, with no
text, counts, IDs or tenant details.

| Case | Action | Required outcome |
|---|---|---|
| V09a-01 | Recall with several matches | Best match first; equal requests give the same order; ties go to the newest, then by ID |
| V09a-02 | Ask for all five layers, some, none and an unknown one | Known layers without data are empty lists; an unknown one is a 400 |
| V09a-03 | Limits of zero, the maximum, one over, negative and not a number | Zero gives an empty layer; the maximum works; the rest are a 400 |
| V09a-04 | Recall JSON content | Readable text built from its fields, a stable ID and the observed time |
| V09a-05 | Recall without a `recall` grant, for a parent, child, similar or unknown scope, or from another tenant | Refused |
| V09a-06 | Revoke or expire the grant after the search and before delivery | Refused; no result is returned |
| V09a-07 | Add matching text in another tenant and in a scope the caller cannot read | The caller's results and their order do not change |
| V09a-08 | A result's event is removed after the search and before delivery | It is not returned |
| V09a-09 | A text budget smaller than the results | Text is cut at a character boundary and marked; every result keeps its ID and source |
| V09a-10 | Time out a recall, then capture | The capture succeeds; the abandoned recall frees its place |
| V09a-11 | Many slow readers and too many connections | Memory and connections stay within their limits; other callers are still served |
| V09a-12 | Capture and recall through the Python SDK, with a timeout, a 409, a 403 and a 503 | Each gives a distinct result or error; a timed-out read leaves the client usable |
| V09a-13 | Run the source plan's §11 container example, criteria 1 to 3 | Matching event found; same ID after a restart with the volume; conflict and denied access as described |
| V09a-14 | Start the container without a token, as its default user, and on an old volume | It refuses to start without a token; runs as a non-root user; leaves the old volume unchanged |
