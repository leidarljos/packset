.. title:: Getting started

:description: Remember two claims in a scratch workspace, rank them, review them, and export the pack.

Everything below runs against a scratch workspace and touches nothing else.
By the end you will have a pack that remembers two claims and ranks them.
It will tell you when to review them, and export them for someone else.

Install from crates.io:

.. code:: console

   $ cargo install --locked packset

``cargo binstall --locked packset`` downloads the same programs already built,
when ``cargo-binstall`` is on the machine. In a checkout of the repository,
``cargo install --locked --path crates/packset-cli`` installs the same package.
Each way ends with a program that prints its version and, in brackets, the
commit it was built from. The commit here is an example:

.. code:: console

   $ packset --version
   packset 0.20.1 (1a2b3c4d)

The encoder is a separate program. Without it search ranks by words, which is
what the samples on this page show. :doc:`How-to <howto>` turns it on.

1. Start the writer
===================

.. code:: console

   $ packset ensure
   packset: listening on 127.0.0.1:8761
   packset: home is ~/.local/share/packset; search is lexical (no embeddings)
   PACKSET_URL=http://127.0.0.1:8761
   INSIDE_MEMORY_URL=http://127.0.0.1:8761
   $ export PACKSET_URL=http://127.0.0.1:8761
   $ packset status demo | jq '{workspace, live}'
   packset: up on http://127.0.0.1:8761 (packsetd ok)
   {
     "workspace": "demo",
     "live": 0
   }

``packset ensure`` starts the writer when it is down and prints the two lines a
shell exports. On a new home it names that directory; the path it prints is
absolute, and the sample shortens the home directory to ``~``. Do not capture
the output with ``$(...)``.

If something else holds port 8761, the error names that process. Set a free
port and start again: ``PACKSET_PORT=8762 packset ensure``.

``packset status`` writes its first line on stderr and a JSON object on stdout,
so a pipe reads the object. A writer whose version or commit is not this
client's names ``packset stop && packset ensure``.

Only one process has the store open. A second ``packsetd`` on the same file
refuses to start and names the process with the lock.

2. Remember two claims
======================

An atom is one claim. Two sentences of at most twenty-nine words each read
best. A longer claim is stored with the reason in ``prose.warning``. A tool
dump is stored with the label ``flag:tool-dump``.

.. code:: console

   $ packset remember --workspace demo "The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25."
   3c7fae3a8b9d86924f68baf1972f268a  lesson  due 2026-09-13T08:54:41.394Z
   $ packset prefer --workspace demo "CombMNZ over RRF for fusing two ballots."
   957e0f1212798ffb4d0a037abd87f09b  preference  due 2026-09-13T08:54:42.394Z
   $ packset status demo | jq '{home, live, live_by_kind}'
   packset: up on http://127.0.0.1:8761 (packsetd ok)
   {
     "home": "~/.local/share/packset",
     "live": 2,
     "live_by_kind": {
       "lesson": 1,
       "preference": 1
     }
   }

Each line gives the id, the kind and the day of the first review. Sending the
same lesson twice returns the stored atom. Sending a contrary lesson closes
the old one's validity window.

3. Ask what the seat knows
==========================

.. code:: console

   $ packset search --workspace demo ballots BM25
   packset: workspace demo
   2.0000  lesson  3c7fae3a8b9d86924f68baf1972f268a  The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25.
   1.0000  preference  957e0f1212798ffb4d0a037abd87f09b  CombMNZ over RRF for fusing two ballots.
   $ packset search --workspace demo rainfall
   packset: workspace demo
   packset: no claims matched "rainfall" in demo

The id is the one ``remember`` or ``prefer`` printed. Right after those writes
the lesson scores 2.0000 and the preference scores 1.0000; the numbers move
as the review clock runs. The score is the panel's, not one scorer's. Two
ballots, a prefix-and-edit scan and BM25+ over an index, are fused by
CombMNZ; see :doc:`Explanation <explanation>` for what was measured.

When no writer is listening, the command returns at once with
``writer is not running on 127.0.0.1:8761; packset ensure starts it``.

4. Review before you forget
===========================

Every new claim is due for review after one day. ``packset grade`` takes the id
at any time and moves that review:

.. code:: console

   $ packset due demo
   packset: nothing is due in demo; the next review is 2026-09-13T08:54:41.394Z
   $ packset grade 3c7fae3a8b9d86924f68baf1972f268a demo
   2026-09-13T09:18:53.394Z

A recalled claim comes back later; ``--lapsed`` brings it back sooner. The next
day ``due`` lists the claim that was left ungraded:

.. code:: console

   $ packset due demo
   2026-09-13T08:54:42.394Z  957e0f1212798ffb4d0a037abd87f09b  CombMNZ over RRF for fusing two ballots.

By default a claim you have not reviewed also sinks in the ranking as its
retrievability falls.

5. Hand the pack over
=====================

.. code:: console

   $ packset export --into bag/data/atoms demo
   2 atoms to bag/data/atoms/demo.jsonl
   $ jq -r .text bag/data/atoms/demo.jsonl
   The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25.
   CombMNZ over RRF for fusing two ballots.

That count is on stderr. Stdout is the cited accessions, one a line, and
nothing else, so a pipe stays a list a deed store can read. These two claims
cite none. The file is one JSON object a line, the same shape as the store's
records. It is the handover this install can make on its own.

``deedar``, the deed store, is a separate program that this install does not ship.
It is documented at https://leidarljos.github.io/deedar/ and installed with
``cargo install --locked deedar-cli``. With it on ``PATH``, the accessions on
stdout (``deed-...`` or ``sha256:...``) are the list that
``deedar export --into bag/data/deeds -`` reads from a pipe. ``ljos handover`` runs
that pipe, seals the bag, and signs it.

Where next
==========

- :doc:`How-to <howto>`: pin a set, ask what was live on a date, turn on the dense scorer, choose a panel.
- :doc:`Reference <reference>`: every verb, endpoint, environment variable, and field.
- :doc:`Explanation <explanation>`: why a pack is not a transcript, and what the retrieval table says.
