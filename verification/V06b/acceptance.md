# V06b acceptance

The limits were set before the first complete measurement.

- All cases pass.
- Scopes with 100,000, 30,000, 10,000, 3,000, 1,000 and 300 vectors of 1,536 dimensions, in one store. Once the texts have
  little in common, and once any two are similar, as many models see them. Each of these is measured twice.
- Every search with a copy returns the same as one without, in every bit. An independent search checks one in ten.
- In every scope that gets a copy, the p95 with it is lower than without. In the largest it is at most 50 ms, without
  the provider's time.
- At most 5% of the searches with a copy have to compare with all vectors after all.
- The search that also makes the copy takes at most 3 s.
- Peak memory of the server stays at most 1,024 MiB, as V06a requires.
- Report for each size: p50, p95 and p99 with and without a copy. Report for an HNSW graph of the same vectors: recall@10
  against exact search, p95, and the time to build it.
- Measured as V06a requires.
