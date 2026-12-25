.. title:: packset architecture

:description: One process writes the pack. Cards are text files, claims are records in one database file, and every other program is an HTTP client.

One process, ``packsetd``, writes the pack, and it answers on ``127.0.0.1`` only.
Cards are text files. Claims, called atoms here, are records in one Lightning
Memory-Mapped Database (LMDB) file. The optional search index is built from
those records with ``milli``, the search library of Meilisearch. Every other
program is an HTTP client.

A write reaches the search index a moment after it is stored. A writer that
stops before then leaves the change in ``memory.milli.queue``, and the next
writer applies it.

Contract
========

- URL: ``PACKSET_URL`` (``INSIDE_MEMORY_URL`` alias); unset, ``http://127.0.0.1:8761``; ``off`` means no pack
- Host: ``127.0.0.1`` only. Never ``localhost``.
- Port: ``8761`` (``PACKSET_PORT``)
- Health: ``packsetd ok``

Split
=====

================== ============================================================================
Crate              Role
================== ============================================================================
``packsetd``       writer (Rust, source in ``packset-cli``, installed by the ``packset`` crate)
``packset-core``   named fuse/diversify/decay panel
``packset-client`` HTTP
``packset-embed``  optional dense encoder
================== ============================================================================

The writer's environment sets the panel: ``PACKSET_FUSE``, ``PACKSET_DIVERSIFY``
and ``PACKSET_DECAY``, by default ``combmnz``, ``mmr`` and ``fsrs``. Unknown names fail
closed.
Cross-encoder second stage: ``PACKSET_RERANK`` or ``/v1/search?rerank=1``,
off by default.

Clients do not open the LMDB.

Entities, and the one that is a citation
========================================

An entity is a free-form name and nothing checks it. The exception is an entity
opening ``deed-`` or ``sha256:``, which names a product in a deed store, and there
the shape is checked where the atom is written rather than found later by a
reader. A bare prefix and a separator that would split the entity into two are
both refused; whether the deed exists is a question the pack cannot ask and does
not try to.

The rule lives in ``packset_core::atom`` (``check_entity`` and ``is_accession``).
The daemon inherits that copy. There is no Python writer.

``packset accessions`` lists the names a workspace cites. That is the pack's
half of the two checks a citation is worth, and
:doc:`Follow the citations <howto>` runs the other half.

How one writer is shared
========================

The worker pool answers requests at once: 4 by default, at most 8. One
logical write runs at a time, so two identical claims arriving together are
stored once. One worker stays free for health, status, the workspace list and
the listing without vectors that a status line reads, when the pool has more
than one. Reads share one parsed snapshot per write. The encoder runs before
the write lock and is warmed at start.

Reads, writes and maintenance (compaction, consolidate, sweep) each wait in
their own queue. A read is served before a write, and maintenance runs only
when both of those queues are empty. Workspaces take turns inside a queue, so
one seat cannot fill it and leave the others waiting. The number running at
once shrinks when a backlog is waiting and the requests that just finished
took more than twice as long as the ones that ran with nothing waiting. It
grows back one at a time. On a quiet seat the limits stay at the ceiling and a
request does not wait.

A full queue answers 503 with ``Retry-After`` and does not run the request. On
Linux, memory pressure is the ten-second stall share from ``/proc/pressure``,
smoothed with an exponentially weighted moving average, and the mode latches
with hysteresis. One sample does not flip it, and a short spike has to show in
the sixty-second share as well. That is the shape of CockroachDB admission
control, which sheds background work before foreground writes, and of Redis
``maxmemory-policy``, which refuses one class of write and keeps another.

While the mode is on, maintenance is paused: compaction, consolidate, sweep,
index rebuilds and the encoding of claims that have no vector yet. A bulk
write, one whose body is over 32 KiB, is answered 503. A small append is admitted. It is synced to an append log of
8 MiB (``PACKSET_APPEND_LOG_MB``) before the answer, so a crash keeps it, and
the atom is stored. The log is the only reason a small append is answered 503,
and then ``Retry-After`` says when to ask again. Shedding the small write would
not free memory on a host whose stall comes from other processes. Reads are
turned away only when the machine is stalled for everyone. Other systems have
no pressure files, and then only a full queue sheds.

``/health`` answers throughout. ``GET /stats`` and ``GET /metrics`` need no token.
They report each queue's depth, the shed counts, the limits, the smoothed
pressure and the append log. ``line`` is ``ok``, or ``busy, retrying`` when work is
waiting or bulk writes are being turned away.

The client sends ``X-Packset-Deadline``, the end of its budget, and a request
still waiting after that is not run. After 503 or 429 ``packset-client`` asks
again. It waits at least ``Retry-After`` when the writer sends one, and otherwise
50 ms tripling up to five seconds, with jitter, for as long as the budget
allows. A refused connection to the local writer is one sentence at once,
unless this command just started that writer. When ``PACKSET_HOME`` names the
pack and ``packsetd`` is on ``PATH`` or ``PACKSET_BIN``, a command other than
``search`` and ``stop`` starts that writer once and waits out the budget for it to
answer. The error after the budget is one sentence.
