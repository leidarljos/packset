A query waits `QUERY_ENCODER_WAIT` for an encoder a document batch is using, and one 10 ms poll can run past that budget.
Past that wait the search ranks by words, `rank` is `lexical`, and `/stats` reports `query_encoder_waits_shed`.
A document encode waits in `lock_dense` until the slot frees.
