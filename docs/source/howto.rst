.. title:: How-to

:description: One task at a time: name a workspace, pin a set, read a date, retire a claim, and turn the dense scorer on.

Each section is one task. The samples run against one pack in page order,
so a claim written in one section is found in the next. Every command finds
the writer on ``127.0.0.1:8761`` with nothing set; ``PACKSET_URL`` points it
elsewhere and ``packset ensure`` prints the address it started.

Name the workspace once
=======================

With nothing set, the workspace is the checkout's origin remote, normalized
to ``git:host/owner/repo``. ``https://github.com/leidarljos/packset.git`` and
``git@github.com:leidarljos/packset.git`` both read as
``git:github.com/leidarljos/packset``. A directory with no origin is ``dir:``
and the absolute path. Set ``PACKSET_WORKSPACE`` to name one for a shell:

.. code:: console

   $ export PACKSET_WORKSPACE=seat
   $ packset remember "Trust rows live in the pack as trust atoms. The settle reads them."
   f10cac02d641b77c36a2d0976764a7b4  lesson  due 2026-09-13T08:54:40.394Z
   $ packset status | jq '{workspace, live}'
   packset: up on http://127.0.0.1:8761 (packsetd ok)
   {
     "workspace": "seat",
     "live": 1
   }

``packset status`` writes its first line on stderr and a JSON object on
stdout. Every verb also takes the workspace as its last argument, and the
writers take ``--workspace WS``.

Pin a set
=========

A set is a named slice of a workspace with its own cards. Pinning one scopes
reads and deduplication to it, and an empty name clears the pin.

.. code:: console

   $ packset pin review
   {"workspace":"seat","set":"review","instructions":""}
   $ packset pin
   {"workspace":"seat","set":"review","instructions":""}
   $ packset pin ""
   {"workspace":"seat","set":"","instructions":""}

Each call prints a JSON object with ``workspace``, ``set`` and ``instructions``.

Ask what was live on a date
===========================

A later claim closes the earlier one it rewrites, and the closed claim keeps
its window. A search ranks the claims that are live now; ``--as-of TS`` ranks
the ones that were live at ``TS``. Here the second claim came a day after the
first:

.. code:: console

   $ packset remember "The default fuse is RRF."
   08be74282f7d68d5a0b2e446559ff7d4  lesson  due 2026-09-13T08:54:45.394Z
   $ packset remember "The default fuse is CombMNZ."
   fbe40406332192eb25cd881cbe7aae7f  lesson  due 2026-09-14T08:54:46.394Z
   $ packset search default fuse
   packset: workspace seat
   1.0000  lesson  fbe40406332192eb25cd881cbe7aae7f  The default fuse is CombMNZ.
   $ packset search --as-of 2026-09-12T20:54:46Z default fuse
   packset: workspace seat
   0.9461  lesson  08be74282f7d68d5a0b2e446559ff7d4  The default fuse is RRF.

``packset atoms --as-of TS`` lists every claim live at ``TS``, and
``GET /v1/search`` takes the same instant as ``as_of``. A time the pack cannot
parse is refused.

Retire a claim
==============

The pack tombstones; it does not erase. The record stays readable and stops
being recalled. ``--why`` names the deed that showed the claim wrong, and may
be left out.

.. code:: console

   $ packset remember "Late interaction is on by default."
   35f138b017b4be162da453b93073fb84  lesson  due 2026-09-14T08:54:49.394Z
   $ packset retract 35f138b017b4be162da453b93073fb84 --why deed-file-encoder-run
   35f138b017b4be162da453b93073fb84  retracted  deed-file-encoder-run
   $ packset search late interaction
   packset: workspace seat
   packset: no claims matched "late interaction" in seat

The seat's ``ljos forget`` does the same with the same field.

Follow the citations
====================

A claim cites a deed when its ``entities`` name the accession: ``deed-...`` or
``sha256:...``. The two stores are joined by that id and nothing else, so an
accession that stands only in the text is not a citation. The HTTP API takes
the field, and its token is the file ``token`` in the pack home:

.. code:: console

   $ export PACKSET_URL=http://127.0.0.1:8761
   $ curl -s -H "Authorization: Bearer $(cat ~/.local/share/packset/token)" $PACKSET_URL/v1/atoms -d '{"workspace":"seat","kind":"lesson","text":"CombMNZ won the fuse table.","entities":["deed-file-fuse-table"]}' | jq -r .id
   ba727e82919499584f5018bff237d76f
   $ packset accessions
   deed-file-fuse-table
   $ packset citers deed-file-fuse-table
   ba727e82919499584f5018bff237d76f  CombMNZ won the fuse table.

``deedar``, the deed store, is not part of the ``packset`` install. It is documented
at https://leidarljos.github.io/deedar/ and installed with
``cargo install --locked deedar-cli``. With it on ``PATH``, the accession list
feeds two checks. ``packset accessions | deedar evidence -`` says whether each
deed's bytes are intact, and ``packset accessions | deedar current -`` whether a
newer deed has replaced it.

Choose the panel
================

The writer fuses its ballots with a named panel. Set the three slots in the
writer's environment, not in a client:

===================== ================================================================================================================== ===========
Variable              Values                                                                                                             Default
===================== ================================================================================================================== ===========
``PACKSET_FUSE``      ``combmnz``, ``combsum``, ``rrf``, ``borda``, ``dowdall``, ``copeland``, ``schulze``, ``ranked-pairs``, ``kemeny`` ``combmnz``
``PACKSET_DIVERSIFY`` ``mmr``, ``dpp``, ``none``                                                                                         ``mmr``
``PACKSET_DECAY``     ``off``, ``on``, ``fsrs``                                                                                          ``fsrs``
===================== ================================================================================================================== ===========

``fsrs`` scales a score by the claim's retrievability from its review clock;
``on`` is a fourteen-day half-life on age. The status names the panel in use:

.. code:: console

   $ packset status | jq .panel
   packset: up on http://127.0.0.1:8761 (packsetd ok)
   {
     "fuse": "combmnz",
     "diversify": "mmr",
     "decay": "fsrs"
   }

:doc:`Explanation <explanation>` says what each was measured against.

See what a task involves
========================

Islands are the natural clusters of the link graph; a cue activates one.
With three more claims in the pack:

.. code:: console

   $ packset remember "A settle under learned trust weighs each vote by its trust row."
   e2eaf3f2377300227844f064aad12d02  lesson  due 2026-09-14T08:54:57.394Z
   $ packset remember "The Org exporter fails on a source block with no language."
   432416424d520c6254dd86fcf13dc612  lesson  due 2026-09-14T08:54:58.394Z
   $ packset remember "Sphinx warns on each grid table the Org exporter wraps."
   6f0ac7c9f12e904489d601252d6c0acc  lesson  due 2026-09-14T08:54:59.394Z
   $ packset islands
   3  Trust rows live in the pack as trust atoms. The settle reads them.
   2  The Org exporter fails on a source block with no language.
   1  CombMNZ won the fuse table.
   1  A settle under learned trust weighs each vote by its trust row.
   $ packset island settle a vote with learned trust
   1.000  seed  e2eaf3f2377300227844f064aad12d02  A settle under learned trust weighs each vote by its trust row.
   0.519  seed  f10cac02d641b77c36a2d0976764a7b4  Trust rows live in the pack as trust atoms. The settle reads them.
   0.094        432416424d520c6254dd86fcf13dc612  The Org exporter fails on a source block with no language.
   0.087        fbe40406332192eb25cd881cbe7aae7f  The default fuse is CombMNZ.
   0.075        08be74282f7d68d5a0b2e446559ff7d4  The default fuse is RRF.
   0.012        6f0ac7c9f12e904489d601252d6c0acc  Sphinx warns on each grid table the Org exporter wraps.

``islands`` prints the size and the first claim of each cluster. The first
column of ``island`` is activation relative to the strongest; ``seed`` marks a
claim search found itself, the rest were reached along links. When the cue
activates nothing, the command prints one line that says so and why.

Add ``--fire`` when the seat goes on to use the island. The strongest eight
fire together and their links gain weight, so the next such cue walks a
heavier path. ``packset fire`` does that for the claims you name:

.. code:: console

   $ packset island --fire settle a vote with learned trust
   1.000  seed  e2eaf3f2377300227844f064aad12d02  A settle under learned trust weighs each vote by its trust row.
   0.519  seed  f10cac02d641b77c36a2d0976764a7b4  Trust rows live in the pack as trust atoms. The settle reads them.
   0.094        432416424d520c6254dd86fcf13dc612  The Org exporter fails on a source block with no language.
   0.087        fbe40406332192eb25cd881cbe7aae7f  The default fuse is CombMNZ.
   0.075        08be74282f7d68d5a0b2e446559ff7d4  The default fuse is RRF.
   0.012        6f0ac7c9f12e904489d601252d6c0acc  Sphinx warns on each grid table the Org exporter wraps.
   $ packset fire f10cac02d641b77c36a2d0976764a7b4 e2eaf3f2377300227844f064aad12d02
   2 fired, 6 changed

A unique prefix of an id resolves, and an id that matches nothing is an
error.

Turn on the dense scorer
========================

The dense ballot needs the ``packset-embed`` binary beside ``packsetd`` or on
``PATH``, and a model it can load. Without them the pack answers on the
lexical ballots, and the status says that no encoder is there:

.. code:: console

   $ packset status | jq .embedder
   packset: up on http://127.0.0.1:8761 (packsetd ok)
   {
     "enabled": true,
     "binary": null,
     "available": false,
     "answering": null
   }

``cargo binstall packset-embed`` installs the published binary, and
``packset stop && packset ensure`` starts the writer again with it. The status
then names the binary, and ``available`` is true.

``packsetd`` starts the encoder as soon as it listens, and answers ``/health``
while the model loads. A search waits up to one second for the encoder. Past
that second it ranks by words, and the answer names the wait. While the
encoder loads, ``embedder.remaining_ms`` estimates how long is left. When the
encoder does not answer, ``embedder.failure`` gives the reason, and search tries
it again after thirty seconds. The :doc:`Reference <reference>` has each field.

Build the encoder from source
-----------------------------

The default build links Open Neural Network Exchange (ONNX) Runtime that you
compiled, or a distro ``libonnxruntime`` of 1.24 or newer that ``pkg-config``
can see. The runtime this ``ort`` publishes as a prebuilt is 1.28.0, and that
is the version to compile. The prebuilt download from cdn.pyke.io is
``--features download-binaries``, off unless named. ``ORT_SKIP_DOWNLOAD=1``,
``ORT_OFFLINE=1`` or ``CARGO_NET_OFFLINE=1`` refuse that download even with the
feature on.

.. code:: console

   $ crates/packset-embed/build-onnxruntime.sh "$HOME/onnxruntime"
   $ ORT_LIB_PATH=$HOME/onnxruntime/lib ORT_PREFER_DYNAMIC_LINK=1 cargo build --release -p packset-embed
   $ export LD_LIBRARY_PATH=$HOME/onnxruntime/lib
   $ target/release/packset-embed --help | head -1
   packset-embed: text in, vectors out

That line also shows that the program finds the library. Without it the loader
of the operating system stops the program before the first line.

``pkg-config`` is tried first. A ``libonnxruntime`` it reports at 1.24 or
newer is the one that is linked. ``ORT_LIB_PATH`` is the directory used when
that probe does not succeed: ``libonnxruntime.so`` for a shared build, or
``libonnxruntime.a`` for a static one. ``ORT_LIB_LOCATION`` is the same
variable. ``ORT_PREFER_DYNAMIC_LINK=1`` selects the shared library; leave it
unset to link the static archive. Point ``PKG_CONFIG_PATH`` at a prefix that
provides ``libonnxruntime.pc`` when that is the library you want.

A build with none of these, and neither feature, stops within the first
minute with this recipe, instead of at the linker once everything else
has compiled. ``PACKSET_EMBED_NO_ORT_CHECK=1`` skips that check.

A build with ``--features load-dynamic`` needs no runtime at build time. It
loads the library that ``ORT_DYLIB_PATH`` names when it starts, for example
``$HOME/onnxruntime/lib/libonnxruntime.so``, and stops with one line when the
variable is not set.

Give it a model without a fetch
-------------------------------

The default model is bge-small-en-v1.5. A checkout of it from the Hugging Face
hub holds ``onnx/model.onnx``, ``tokenizer.json``, ``config.json``,
``special_tokens_map.json`` and ``tokenizer_config.json``. When those files are
present, nothing is fetched. The program reads one JSON object a line and
answers each with a vector, so one line shows that the model loads:

.. code:: console

   $ export PACKSET_EMBED_MODEL_PATH=$HOME/models/bge-small-en-v1.5
   $ echo '{"id":"a","text":"Trust rows live in the pack."}' | packset-embed | jq -c '{id, numbers: (.v | length)}'
   {"id":"a","numbers":384}

Without that variable the same files under
``$PACKSET_EMBED_CACHE/user/bge-small/`` are used. The cache is
``$XDG_CACHE_HOME/packset/embed`` unless ``PACKSET_EMBED_CACHE`` names another
directory. When a file is missing from the directory, the program stops and
names the file. When the directory itself is missing, the model is fetched
from Hugging Face, and ``HF_HUB_OFFLINE=1`` refuses that. ``e5-large-v2`` is never
fetched: it is read from ``user/e5-large-v2/`` only.

Rank by the words, not the age
==============================

The default search adds a fourteen-day half-life on the lexical ballots
and scales the fuse by retrievability. A lesson from January that shares
the question's words then sits behind fresher lookalikes, and the cut at
k never returns it. ``--rank relevance`` keeps the lexical, BM25 and cosine
scores and leaves that decay off.

.. code:: console

   $ packset search --rank relevance default fuse
   packset: workspace seat
   packset: rank: relevance
   2.0000  lesson  fbe40406332192eb25cd881cbe7aae7f  The default fuse is CombMNZ.
   1.0000  lesson  ba727e82919499584f5018bff237d76f  CombMNZ won the fuse table.
   $ curl -s -H "Authorization: Bearer $(cat ~/.local/share/packset/token)" "$PACKSET_URL/v1/search?workspace=seat&q=fuse&rank=relevance" | jq .rank
   "relevance"

``GET /v1/status`` lists ``search.ranks``; an older writer has no ``search``
object, and a client should keep the default order then.

Run the second stage on one question
====================================

The second stage reorders the best twenty hits with a cross-encoder, a model
that reads the question and a claim together. It is measured, and off by
default. Ask for it per query, or set ``PACKSET_RERANK=1`` on the writer. It needs
the encoder. Without one the first-stage order stays, and the command says so:

.. code:: console

   $ packset search --rerank default fuse
   packset: workspace seat
   packset: rerank: absent
   1.9999  lesson  fbe40406332192eb25cd881cbe7aae7f  The default fuse is CombMNZ.
   1.0000  lesson  ba727e82919499584f5018bff237d76f  CombMNZ won the fuse table.
   $ curl -s -H "Authorization: Bearer $(cat ~/.local/share/packset/token)" "$PACKSET_URL/v1/search?workspace=seat&q=fuse&rerank=1" | jq .rerank
   "absent"

With an encoder that line reads ``rerank: cross-encoder``, and each hit the
stage scored carries ``rerank_score`` in ``--json``. A lone hit reads
``rerank: settled``: one candidate cannot be reordered, so the stage answers
without a model call.

Export for a handover, import from one
======================================

.. code:: console

   $ packset export --into bag/data/atoms seat
   7 atoms to bag/data/atoms/seat.jsonl
   deed-file-fuse-table

The count is on stderr. Stdout is the cited accessions, one a line, and
nothing else. A pipe to ``deedar export --into bag/data/deeds -`` then puts
those deeds beside the claims.

Import is one ``POST /v1/atoms`` per line of the ``.jsonl``. The seat's
``ljos receive --import`` does that after checking the bag. Trust rows travel
the same way.

Serve many agents
=================

One writer serves every client on the seat. ``PACKSET_WORKERS`` sets its
worker pool, 4 by default and at most 8. The ``hammer`` example in this
repository measures it: 32 clients, 100 operations each.

.. code:: console

   $ PACKSET_WORKERS=8 packsetd --port 8761
   $ PACKSET_URL=http://127.0.0.1:8761 cargo run --release -p packset-daemon --example hammer -- 32 100
   32 clients x 100 ops: 9600 requests in 78.44s, 122 req/s, 0 errors
   remember  p50 532.8ms  p95    1.0s  p99    1.3s  max    1.5s
   search    p50  78.4ms  p95 189.6ms  p99 351.5ms  max 633.0ms
   status line: 294 of 294 answered within 300 ms, p50 10.0ms  p95 43.7ms

This run shared a 16-core desktop processor with other jobs and kept the pack
on an ordinary disk. A quiet machine answers sooner.

A client that is told to wait asks again inside its budget, and a full
queue answers 503 with ``Retry-After``. ``GET /stats`` shows each queue's
depth, the shed counts and the limits. :doc:`Architecture <architecture>`
says how the writer orders the work. A second host is not a second writer:
it is a client over the network, or its own pack.

``packsetd --supervise`` starts the writer and starts it again when the
process is killed or exits with an error. A stop signal ends the loop. The
parent does not open the pack, so it stays small, and it needs no root.

Run the retrieval benchmark
===========================

.. code:: console

   $ curl -sSLO https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json
   $ PACKSET_LOCOMO_CONVERSATIONS=3 cargo run --release -p packset-daemon --example locomo -- locomo10.json
   3 conversations, 1451 turns, 383 answerable questions (114 adversarial or unlabelled, excluded)
   link graph: 8650 edges, 6.0 per turn, widest 8

   arm                          R@1       R@5      R@10      R@20     hit@1     hit@5    hit@10    hit@20    nDCG@5
   ----------------------------------------------------------------------------------------------------------------
   lexical                    0.300     0.484     0.540     0.622     0.326     0.533     0.590     0.679     0.412
   bm25                       0.313     0.509     0.565     0.627     0.334     0.561     0.619     0.681     0.427
   bm25 rm3                   0.264     0.460     0.553     0.625     0.285     0.509     0.601     0.681     0.377
   dense                      0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000
   lexical+bm25 (shipped)     0.324     0.510     0.590     0.643     0.347     0.567     0.648     0.700     0.433
   lexical+bm25+dense         0.324     0.510     0.590     0.643     0.347     0.567     0.648     0.700     0.433
   bm25+dense                 0.313     0.512     0.566     0.627     0.334     0.564     0.621     0.681     0.429
   bm25 rm3+dense             0.264     0.462     0.553     0.625     0.285     0.509     0.601     0.681     0.378
   late                       0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000
   bm25+late                  0.313     0.512     0.566     0.627     0.334     0.564     0.621     0.681     0.429
   m3 pooled                  0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000
   bm25+m3 pooled             0.313     0.512     0.566     0.627     0.334     0.564     0.621     0.681     0.429
   m3 sparse                  0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000
   bm25+m3 sparse             0.313     0.512     0.566     0.627     0.334     0.564     0.621     0.681     0.429
   m3 sparse+late             0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000     0.000

``PACKSET_LOCOMO_CONVERSATIONS=3`` scores three conversations for a quick
run; the numbers are then comparable to each other and not to a full run.
The program goes on with the same rankings read as sessions and with every
panel it knows.
