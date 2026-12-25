.. title:: packset

:description: packset keeps the claims a person or an agent chose to remember, ranks them on search and brings each back for review.

.. raw:: html

   <div class="vi-hero">
     <div class="vi-hero-brand">
       <img class="vi-hero-mark" src="_static/mark.svg" width="64" height="64" alt="" />
       <div>
         <p class="vi-hero-name">packset</p>
         <p class="vi-hero-tag">What does this seat know, standing?</p>
       </div>
     </div>
     <p class="vi-hero-tagline">A seat is one person or agent on one machine. packset keeps the claims it was told to remember, finds them by their words, and brings each back for review.</p>
     <div class="vi-hero-actions">
       <a class="vi-btn vi-btn-gold" href="getting-started.html">Get started</a>
       <a class="vi-btn vi-btn-ghost" href="reference.html">Reference</a>
     </div>
   </div>

Install
=======

.. code:: console

   $ cargo install --locked packset

First minute
============

.. code:: console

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

Two claims, written on purpose, each with a review date a day out. A search
lists the lesson first, then the standing choice. The :doc:`tutorial <getting-started>`
goes on from these two claims to review and handover.

What it does
============

A pack is what a seat has decided to keep. Each claim is one or two sentences
that someone wrote on purpose; nothing is taken from a transcript. Search
scores the claims in several ways and combines the scores. A review clock
brings each claim back before it is forgotten, and a claim that nobody reviews
sinks in the ranking.

``packset ensure`` starts the writer when it is down: one process, ``packsetd``,
that keeps the claims in one file and answers this machine only. Every other
program is a client of it, and with nothing set each one finds it on the
default port. The encoder, which also finds claims by meaning, is a separate
program, ``packset-embed``. The pack answers without it, and the :doc:`how-to <howto>` turns it
on.

``cargo binstall --locked packset`` downloads the same programs already built.
In a checkout of the repository,
``cargo install --locked --path crates/packset-cli`` installs them.

Measured
========

LongMemEval\ :sub:`S` is a public benchmark of questions about past conversations. On
its 470 answerable questions, search by words (BM25+) finds 0.914 of the
sessions that hold the evidence in its first five results. With the
e5-large-v2 encoder added it finds 0.949. A local reader with seven billion
parameters then answers 0.549 of the questions, and 0.634 when it is given the
right sessions. The :doc:`explanation <explanation>` has every row and how it was measured.

.. toctree::
   :maxdepth: 1
   :caption: Guides
   :hidden:

   getting-started
   howto
   reference
   explanation
   architecture
   seat
