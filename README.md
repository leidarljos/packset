# packset

What does this seat know, standing? A pack of written claims with a review
clock: one claim per atom, written on purpose, never mined from a
transcript; ranked by a measured panel of scorers; reviewed before it is
forgotten; faded when it is not; retracted with the deed that showed it
wrong. One daemon owns one LMDB file and every tool is a client.

Docs: https://leidarljos.github.io/packset/

| Page | What it answers |
|---|---|
| [Getting started](https://leidarljos.github.io/packset/getting-started.html) | A scratch pack that remembers two claims and ranks them |
| [How-to](https://leidarljos.github.io/packset/howto.html) | Review, island, handover, one writer |
| [Reference](https://leidarljos.github.io/packset/reference.html) | Verbs, atoms, the daemon |
| [Explanation](https://leidarljos.github.io/packset/explanation.html) | Why write on purpose, and what was measured |

The seat that sits on this pack is documented at https://leidarljos.github.io.

## Install

From crates.io, which needs a network:

```console
$ cargo install --locked packset
# or, when cargo-binstall is already installed: cargo binstall --locked packset
$ packset ensure
```

Without a network, cargo reports that `packset` is not in the registry.
`cargo install --locked packset` does not build a checkout of this repository.

The package in a checkout is `packset`, and its path is `crates/packset-cli`:

```console
$ cargo install --locked --path crates/packset-cli
$ packset ensure
```

`cargo build --release -p packset` builds that same package in the tree, and `bin/packset` runs the binary.
`cargo install --locked --path .` does not: the workspace root is not a package.
`cargo build --release -p packset-cli` and `-p packset-daemon` do not produce it.
There is no package named `packset-cli`, and `packset-daemon` is the library.

`cargo binstall packset` downloads `packset-v<version>-<target>.tar.gz`.
Hosts are aarch64-apple-darwin and x86_64-apple-darwin.
Linux hosts are aarch64-unknown-linux-gnu and x86_64-unknown-linux-gnu.
The archive holds packset, packsetd, packset-mcp and packset-embed.
The Linux archive is built on Ubuntu 22.04 and runs on glibc 2.35 or newer.
A .sha256 file is published beside the archive.
`--locked` builds from source when the target has no archive.
That source build uses Cargo.lock.

That installs `packset`, the writer `packsetd` and the read-only MCP
surface `packset-mcp`. The `packset-daemon` crate on crates.io stops at
0.9.21, from before `packset` carried `packsetd`; do not install it. `packset-embed`, the optional dense encoder, is its
own crate and links a source-built or system Open Neural Network Exchange
(ONNX) Runtime. The prebuilt
runtime from cdn.pyke.io is the `download-binaries` feature. The pack
answers without the encoder, and search stays lexical.

## First minute

```console
$ packset remember --workspace demo "BM25+ is the default lexical scorer. It beat BM25 by two points."
3f9c...  lesson  due 2026-09-13T08:54:37.394Z
$ packset search --workspace demo lexical scorer
packset: workspace demo
1.0000  lesson  3f9c...  BM25+ is the default lexical scorer. It beat BM25 by two points.
$ packset due demo       # the same day: nothing is due, and the next review
$ packset island lexical scorer         # the memories a task activates
```

The id is 32 hex digits. The transcript shortens it. The score is the
panel's; one fresh claim that shares the question's words scores 1.0000,
and the number moves as the review clock runs. The same day, `due` names
the next review instead of listing a claim. A down writer answers at once
and names `packset ensure`.

## What holds

- Writes are `remember` and `prefer`, stored as given. Two sentences of at most twenty-nine words each read best, and a longer claim is stored with the reason in `prose.warning`. Nothing is extracted from a transcript.
- Every claim has a validity window and a review clock (FSRS). Retrievability scales search; on a longitudinal corpus it ranks a recalled claim first 0.947 of the time against 0.230 for words alone.
- A later claim closes the earlier one it rewrites; the closed one keeps its window for an as-of read (`packset search --as-of TS`, `packset atoms --as-of TS`). `consolidate` runs the rule over what is held.
- Search fuses a prefix scan, BM25+ and a dense ballot. The default top k adds a fourteen-day half-life and retrievability. `packset search --rank relevance` (or `/v1/search?rank=relevance`) selects that top k by lexical, BM25 and cosine alone; `GET /v1/status` lists `search.ranks`, and an older writer omits `search`. `packset search --rerank` (or `PACKSET_RERANK=1` / `/v1/search?rerank=1`) runs the measured cross-encoder over the top 20 and returns its score as `rerank_score` (null when the stage did not score the hit); off by default. LongMemEval_S session retrieval, 470 answerable questions: 0.889 hit@1 and 0.949 recall@5 for BM25+ fused with e5-large-v2. hit@1 counts a question whose top result is a session holding its evidence; recall@5 is the share of evidence sessions in the top five, averaged over questions. These numbers score retrieval; answer accuracy on the same 470 is 0.549 (explanation page). MemoryAgentBench, scored per source as its paper scores it, with a seven-billion-parameter reader: lexical retrieval answers 0.568 of the accurate-retrieval questions (95% CI 0.530 to 0.605), below the published BM25 row of 0.605 with a hosted reader, and the replacement rule answers 0.395 of the conflict-resolution questions at 262K.
- A workspace holds at most `PACKSET_LIVE_CAP` live claims (twenty thousand); past it the least retrievable lessons are forgotten as tombstones. Every claim carries the seat that wrote it.
- Forgetting by neglect: a review left due past twice its interval lapses as a missed review would, and a never-recalled lesson missed three times is forgotten. The writer sweeps once a day; `packset sweep` runs it now.
- Claims link by shared names; links carry weights that use strengthens; `island` returns the cluster a task activates.
- One writer, one LMDB file. Zero errors at 32 clients, and a herd of 32 writing 6400 distinct claims into one workspace loses none of them. A second host is a second pack; a signed handover crosses. The hammer rerun, 200 operations a client, measured:

  | Clients | Requests | Wall | Rate | Errors | Workspace |
  |---:|---:|---:|---:|---:|---|
  | 1 | 600 | 9.89 s | 61 req/s | 0 | separate |
  | 4 | 2400 | 20.89 s | 115 req/s | 0 | separate |
  | 16 | 9600 | 86.18 s | 111 req/s | 0 | separate |
  | 32 | 19200 | 131.55 s | 146 req/s | 0 | separate |
  | 4 | 2400 | 15.55 s | 154 req/s | 0 | shared, 799 live + 1 closed of 800 |
  | 16 | 9600 | 105.97 s | 91 req/s | 0 | shared, 3192 live + 8 closed of 3200 |
  | 32 | 19200 | 292.56 s | 66 req/s | 0 | shared, 6382 live + 18 closed of 6400 |
  | 32 | 19200 | 826.18 s | 23 req/s | 0 | shared, 6382 live + 18 closed of 6400 (rerun 2026-10-08; slower container, same counts) |
- Trust rows and personas live in the pack and reach the seat's consensus.
- `origin` and `source.basis` say who stood behind a claim, and the pack keeps them from rising: `user-declared` ranks above every other origin and `person` above every other basis. An update, or a post over a live id, may keep or lower them; only an accept raises an origin, and a record with no origin reads as `unknown`. `provenance_floor` keeps the lowest each part has held. An update does not stamp a basis the write did not send. The pack does not decide who may create. A client that posts a new atom can still say `user-declared` and `person`, and the pack stores what it was told. Who may write as the person is the seat's call ([ljos](https://leidarljos.github.io)), not the pack's.
- Credential-shaped text, hidden characters, and text that instructs the reader are stored.
  The atom's `warnings` names them, and a card is written with the same lines in the answer.
  A prose miss on an atom is `prose.warning` on every origin.
  Prose past a card's ceiling is refused.
  `PACKSET_HOLD_AGENT_WRITES` is ignored: an `agent-derived` write and a hook write are stored at once.
  A cheap-model job off its point in the cycle is proposed with `warning` on the proposal.

The numbers, their jobs and how to regenerate them are on the [explanation page](https://leidarljos.github.io/packset/explanation.html). The MemoryAgentBench scorer and verdict files are private; I share them on request.

## Crates

| Crate | Carries |
|---|---|
| `packset-core` | the atom, the prose limit, BM25+, the panel, decay, islands, the review clock |
| `packset-daemon` | `packsetd`: LMDB store, HTTP, the encoder child; a library in the workspace, its binary ships in `packset`. Unpublished since 0.10.0, so crates.io stops at 0.9.21 |
| `packset-client` | the HTTP client every tool uses |
| `packset-cli` | the `packset` crate: `packset`, `packsetd`, `packset-mcp` |
| `packset-mcp` | the read-only MCP surface, built by `packset` from its source tree |
| `packset-embed` | dense, late, sparse and cross-encoder models as one child |

The retrieval, forgetting, islands, trust, many-clients and benchmark
sections that used to sit here are on the site's explanation page, with
every arm that lost.

## License

MIT.
