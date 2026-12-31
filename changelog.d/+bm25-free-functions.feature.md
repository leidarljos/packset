Callers that keep their own document frequencies and lengths can score
Okapi BM25 without an index.
`packset_core::bm25` exposes `idf`, `length_norm` and `saturation`.
One document length is normalised once and reused for every term.
The defaults are `k1 = 1.2` and `b = 0.75`.
