# packset

What does this seat know, standing? A seat is one person or agent on one
machine. A pack holds the claims it was told to remember: one claim per atom,
written on purpose, never taken from a transcript. A measured panel of scorers
ranks them. A claim comes up for review before it is forgotten, fades when
nobody reviews it, and is retracted with the record that showed it wrong. One
process writes one database file, and every tool is a client of it.

Docs: https://leidarljos.github.io/packset/

| Page | What it answers |
|---|---|
| [Getting started](https://leidarljos.github.io/packset/getting-started.html) | A scratch pack that remembers two claims and ranks them |
| [How-to](https://leidarljos.github.io/packset/howto.html) | Pin a set, read a date, follow a citation, turn on the encoder |
| [Reference](https://leidarljos.github.io/packset/reference.html) | Verbs, atoms, the daemon |
| [Explanation](https://leidarljos.github.io/packset/explanation.html) | Why write on purpose, and what was measured |

`ljos`, the command for a seat, uses this pack: https://leidarljos.github.io.

## Install

```console
$ cargo install --locked packset                     # from crates.io
$ cargo install --locked --path crates/packset-cli   # from a checkout
```

Either installs `packset`, the writer `packsetd` and `packset-mcp`, a
read-only Model Context Protocol (MCP) server.
`cargo binstall --locked packset` downloads the
[release archive](https://github.com/leidarljos/packset/releases) instead,
for Linux (glibc 2.35 or newer) and macOS on x86-64 and ARM64. The archive
also holds `packset-embed`, the optional dense encoder. The pack answers
without it, and search then ranks by words.

In a checkout, `cargo build --release -p packset` builds the same programs
and `bin/packset` runs the command. `cargo install --locked --path .` does not
work: the workspace root is not a package. There is no package named
`packset-cli`, and the `packset-daemon` crate on crates.io stops at 0.9.21;
do not install it.

## First minute

<!-- [[[cog cog.out(samples.markdown("first-minute")) ]]] -->
```console
$ packset ensure
packset: listening on 127.0.0.1:8761
packset: home is ~/.local/share/packset; search is lexical (no embeddings)
PACKSET_URL=http://127.0.0.1:8761
INSIDE_MEMORY_URL=http://127.0.0.1:8761
$ packset remember --workspace demo "The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25."
b7899bda20e5f8572dddf62e36a928de  lesson  due 2026-09-13T08:54:39.394Z
$ packset prefer --workspace demo "CombMNZ over RRF for fusing two ballots."
1f98fcb3c7c1f2b02a7f4fb86cf1e2d0  preference  due 2026-09-13T08:54:40.394Z
$ packset search --workspace demo ballots BM25
packset: workspace demo
2.0000  lesson  b7899bda20e5f8572dddf62e36a928de  The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25.
1.0000  preference  1f98fcb3c7c1f2b02a7f4fb86cf1e2d0  CombMNZ over RRF for fusing two ballots.
$ packset due demo
packset: nothing is due in demo; the next review is 2026-09-13T08:54:39.394Z
$ packset island --workspace demo which lexical scorer
1.000  seed  b7899bda20e5f8572dddf62e36a928de  The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25.
```
<!-- [[[end]]] -->

Each write prints the claim's id, its kind and its first review. The score is
the panel's, and it moves as the review clock runs. `island` prints the claims
a task activates.

## What holds

- Writes are `remember` and `prefer`, stored as given. Nothing is extracted from a transcript.
- Every claim has a validity window and a review clock. A later claim closes the earlier one it rewrites, and the closed one still answers for its dates (`--as-of TS`).
- Search fuses a prefix scan, BM25+ and, with the encoder, a dense ballot. On LongMemEval_S session retrieval, 470 answerable questions, BM25+ fused with e5-large-v2 finds 0.949 of the evidence sessions in the top five. Answer accuracy on the same questions is 0.549.
- Claims link by shared names, use strengthens a link, and `island` returns the cluster a task activates.
- A lesson nobody recalls and that misses three reviews is forgotten as a tombstone that says why. A workspace keeps at most `PACKSET_LIVE_CAP` live claims, twenty thousand by default.
- One writer, one file. 32 clients writing 6400 distinct claims into one workspace lose none of them. A second host is a second pack, and a signed handover crosses.
- `origin` and `source.basis` say who stood behind a claim, and no update raises them. The pack stores what a client says about itself; who may write as the person is the seat's call.
- Text that looks like a credential or an instruction is stored with a label that says so.

The numbers, the arms that lost, their jobs and how to regenerate them are
on the [explanation page](https://leidarljos.github.io/packset/explanation.html).

## Crates

| Crate | Carries |
|---|---|
| `packset-core` | the atom, the prose limit, BM25+, the panel, decay, islands, the review clock |
| `packset-daemon` | `packsetd` as a library: store, HTTP, the encoder child. The `packset` crate installs its binary |
| `packset-client` | the HTTP client every tool uses |
| `packset` | `packset`, `packsetd` and `packset-mcp`, in `crates/packset-cli` |
| `packset-embed` | dense, late, sparse and cross-encoder models as one child process |

## License

MIT.
