# LongMemEval

Measures how well questions about long conversations are answered from what AnvayDB remembers, with the questions of
[LongMemEval](https://github.com/xiaowu0162/LongMemEval). **AnvayDB has no result yet.** So far the harness was only
tested with made-up conversations and stand-in models (`./bolt evals`), which says nothing about AnvayDB.

**A run sends the conversations to the models that you name, and costs money.** Decision 0018 has the reasons for how it
works.

1. Download `longmemeval_s_cleaned.json` as the project's README says. Its page names the MIT license. It is
   not part of this repository, and what a run stores has parts of it.
2. Write the settings:

   ```json
   {
     "seed": 1, "workers": 4, "backends": ["lexical", "hybrid", "full-history", "no-memory"],
     "limits": {"events": 50, "context_bytes": 65536},
     "embedding": {"url": "https://models.example/v1/embeddings", "model": "example-embedding", "dimension": 1536,
       "key_env": "EMBEDDING_KEY", "usd_per_million_tokens": 0.1},
     "reader": {"url": "https://models.example/v1/chat/completions", "model": "example-reader", "key_env": "READER_KEY",
       "timeout_s": 120, "tries": 3, "pause_s": 2, "max_output_tokens": 500, "options": {},
       "usd_per_million_tokens": {"input": 1, "output": 4}},
     "judge": {"url": "https://models.example/v1/chat/completions", "model": "gpt-4o-2024-08-06", "key_env": "JUDGE_KEY",
       "timeout_s": 60, "tries": 5, "pause_s": 2, "max_output_tokens": 10, "options": {"temperature": 0},
       "usd_per_million_tokens": {"input": 2.5, "output": 10}},
     "judge_again": 50, "usd_limit": 5
   }
   ```

   The prices are examples. Enter those of your provider, or the limit is worth nothing. Some models want
   `"limit_field": "max_completion_tokens"`.
3. Try it with a file of a few questions of your own first, to see what a question costs.
4. Run it. The same command goes on with a run that was stopped, by you, by a failure or by its limit. Limit,
   prices, workers and keys can be changed for that, and nothing else:

   ```bash
   cargo build --release --locked -p anvay-api
   python3 evals/longmemeval/run.py --config config.json --dataset longmemeval_s_cleaned.json --output target/longmemeval
   ```

`report.json` has the figures, `manifest.json` all that they depend on, `found.jsonl` what the search
found, `answers.jsonl` the answers, and `hypotheses-*.jsonl` the answers in the format of the official evaluator.
