.. title:: Explanation

:description: Why a pack stores written claims, and how search, decay, islands, and the one writer behave.

A pack is not a transcript
==========================

Most memory layers for agents mine a transcript for facts and index what
they find. The pack refuses that path. Nothing is extracted on write. A
claim exists because a person or a seat wrote it, in two sentences at most,
and said what kind of claim it is. Text that was merely read never becomes
text that is remembered. A seat has to say what it learned, and in return
every claim has an author, a time, and a window of truth. A wrong claim is
closed or retracted with the deed that showed it wrong.

What a search ranks
===================

Two lexical ballots always run: a prefix-and-one-edit scan that finds a
claim through a typo, and BM25+ over an inverted index that weighs a word by
how much it narrows the pack. A dense ballot runs when an encoder is
present. It orders by cosine plus a tenth of trust. Age is not in
that score: a client reads ``dense_rank`` as the encoder's order, and
one day of age is about the gap between the first cosine and the
fifth. The lexical scores still add the fourteen-day half-life, and
the fuse reads those scores, then scales them by retrievability.
``rank=relevance`` (``packset search --rank relevance``, or
``GET /v1/search?rank=relevance``) chooses the top k from the lexical,
BM25 and cosine scores alone, so a lesson from January that scores
above a fresher lookalike is not cut for it. Without that flag the
order above applies. ``GET /v1/status`` lists ``search.ranks``; an older
writer omits ``search``. The panel fuses the ballots by CombMNZ
and diversifies by maximal marginal relevance (MMR).
Each default was measured on LoCoMo (doi:10.48550/arXiv.2402.17753), 1986
questions over ten conversations with labelled evidence turns, loaded as
atoms so the scorer is what is measured:

==================================== ===== =====
Arm                                  hit@1 hit@5
==================================== ===== =====
BM25, turns                          0.615 0.716
BM25+, turns                         0.635 0.732
BM25+, passage windows of six turns  0.668 0.771
passage BM25+ fused with e5-large-v2 0.736 0.812
published lexical plus dense system  0.752 0.829
==================================== ===== =====

Dirichlet language-model scoring lost to BM25+. SPLADE++ alone scored
0.637 and fused to 0.714, level with the dense ballot. A cross-encoder
second stage did not beat the free fusion and is off by default. The
diversify slot made no difference to recall, which is the wrong benchmark
for it: the slot is for not answering the same claim four ways, and
LoCoMo has nothing to suppress. The table above is the measured excerpt.
There is no second table on the README.

On LongMemEval\ :sub:`S` (doi:10.48550/arXiv.2410.10813), 470 answerable questions
over about fifty sessions each, BM25+ alone reaches 0.914 recall@5 at
session granularity and 0.855 hit@1. Preference questions are the weak
type at 0.30 to 0.47 hit@1. With an encoder, the e5-large-v2
ballot alone is worse than the lexical one at session granularity
(0.63 hit@1 against 0.84 on the first hundred questions) and CombMNZ
fusion of the two is better than either. Over every
answerable question (470) CombMNZ (BM25+ plus e5-large-v2)
reaches 0.889 hit@1, 0.949
recall@5 and 0.981 recall@10 against the lexical ballot's 0.855, 0.914
and 0.952; by type the gain is largest where the lexical ballot is weakest,
preference questions (0.667 against 0.467 hit@1, thirty of them) and
multi-session questions (0.934 against 0.851), and knowledge-update
questions are the one type where lexical alone has the right session first
slightly more often (0.972 against 0.944 hit@1) with the same recall@5. A
cross-encoder
second stage does not help here: bge-reranker-base over the windows of the
fused top twenty sessions, sessions reordered by their best window, falls
to 0.780 hit@1 and 0.940 recall@5 on the same hundred questions. A window
is what fits that model's input, and a window without its session is a
worse witness than the session's own dense vector; the arm stays opt-in
(``PACKSET_LME_RERANK``) as a measured negative.

Recency by age is the second negative, and it bears on the memory model.
An arm that scales the fused score by the pack's temporal slot (a
fourteen-day half-life) for the age of each session at the question's
date falls from 0.889 to 0.551 hit@1 over the 470 questions, and loses on
every type but temporal reasoning (0.850 against 0.811). It loses even on
knowledge-update questions (0.431 against 0.944), where the intuition
says the latest session should win: the sessions that answer are not the
newest in the haystack, only newer than the one they supersede. Forgetting
by age alone throws away what a question needs; the pack's default decay
is by review, retrievability from the clock of what was recalled and when,
which a chat log without reviews cannot exercise and which this arm was
the closest public proxy for.

A window is the right shape of time for retrieval, and it is small here.
The window arm reads the time a question names (a date, a month, a count
of units ago, last week or month) into a window over the sessions and
scores those inside twice: the pack's as-of read over the benchmark, a
filter the question asks for. Fifteen of the 470 questions name a time
the parser reads; on temporal-reasoning questions hit@1 moves from 0.811
to 0.835 and recall@5 from 0.899 to 0.878, the rest are unchanged. Most
temporal questions in this benchmark ask how long after one event another
came, which names no time to window on; there the work is the reader's,
and the answer-accuracy harness can hand it the seat's reading of time
(every session's distance from the question in days, and the supersession
rule) rather than raw timestamps. Measured against the raw prompt on the
same 350 questions of the four types the framing is for, with a reader of
seven billion parameters:
0.420 against 0.431 overall; temporal reasoning 0.339 against
0.315, three questions gained; multi-session 0.331 against 0.372, five
lost; knowledge-update 0.778 against 0.792; preference 0.267 against
0.300. Marking distances alone is within noise for this reader. Doing
the arithmetic for it is not: the same prompt with the days between every
pair of retrieved sessions listed after them answers 0.460 over the same
350 questions, temporal reasoning 0.386 against the raw prompt's 0.315,
knowledge-update 0.819 against 0.792, multi-session and preference
unchanged. A question that asks how long after one event another came is
answered by one of those lines once the reader has placed the events; a
reader of that size places them and does not subtract dates. The store knows every
date, so the store subtracts. This is the reading the harness runs by
default (``--no-timeline`` is the benchmark's own prompt) and
``scripts/longmemeval_qa.py`` in this repository runs both readings.

On LoCoMo at turn granularity, where the unit is the dialogue turn the
benchmark marks as evidence, the fused panel finds an evidence turn first
0.414 of the time and within ten 0.759, against 0.318 and 0.647 for the
lexical ballot over 1986 questions; a turn is a short witness, so the
answer-accuracy run hands the reader ten or twenty of them. Over the 1540
questions outside the adversarial category, same reader and judge,
each turn dated and marked with its distance from the question:

============================ ========= ======== =========== ========== =====
arm                          multi-hop temporal open-domain single-hop all
============================ ========= ======== =========== ========== =====
evidence turns (oracle)      0.759     0.533    0.490       0.854      0.747
turns, fused panel, top 20   0.525     0.396    0.406       0.793      0.637
turns, fused panel, top 10   0.422     0.352    0.365       0.738      0.577
turns, lexical alone, top 10 0.312     0.321    0.344       0.627      0.488
============================ ========= ======== =========== ========== =====

At the same depth the fused panel answers nine points more than the
lexical ballot; twenty turns reach 85% of the ceiling. Depth helps
multi-hop questions most, since their evidence is several turns apart;
the ceiling itself is the reader's, and this reader gets half
the temporal and open-domain questions even when handed the evidence.

Two systems publish on the same benchmarks and do a different job. Mem0
(doi:10.48550/arXiv.2504.19413) reports a 26% relative gain in an
LLM-judged score over a proprietary memory on LoCoMo, with a 91% lower p95
latency than full context; Zep (doi:10.48550/arXiv.2501.13956) reports
94.8% against MemGPT's 93.4% on the deep memory retrieval set and up to
18.5% higher accuracy on LongMemEval. Both numbers are answer accuracy
through a model over an extracted transcript memory. The pack's rows are
retrieval recall over claims a person or agent wrote on purpose: same
benchmark, a different job. The shared metric is answer accuracy, and the
harness now has the seam for it: ``PACKSET_LME_DUMP`` writes the sessions
each arm retrieved, and ``scripts/longmemeval_qa.py`` hands the top sessions
of one arm to a reader model with the benchmark's own reading prompt, then
to a judge with the benchmark's type-specific question, and reports
accuracy by type beside an ``oracle`` arm that reads the labelled sessions.
The reader and judge are any OpenAI-compatible endpoint, named in the
report; a row there is that model's as much as the retriever's.

The first such row, on the first hundred questions (64 single-session-user,
36 multi-session), with ``Qwen2.5-7B-Instruct`` (``Q5_K_M``) as reader and judge on
one 12 GB GPU and the top five sessions handed to the reader:

========================== =================== ============= =====
arm                        single-session-user multi-session all
========================== =================== ============= =====
labelled sessions (oracle) 0.938               0.250         0.690
sessions, fused panel      0.875               0.194         0.630
sessions, lexical alone    0.797               0.167         0.570
========================== =================== ============= =====

Over every answerable question (470), same reader, same prompts, top five
sessions:

========================== ======== ===== ========= ========== ===== ======== =====
arm                        k-update multi assistant preference user  temporal all
========================== ======== ===== ========= ========== ===== ======== =====
labelled sessions (oracle) 0.778    0.405 0.982     0.467      0.938 0.504    0.634
sessions, fused panel      0.792    0.355 0.911     0.300      0.891 0.323    0.549
sessions, lexical alone    0.819    0.298 0.911     0.267      0.812 0.346    0.532
========================== ======== ===== ========= ========== ===== ======== =====

The fused panel reaches 87% of the ceiling and beats the lexical ballot
where retrieval decides (multi-session, single-session-user, preference);
the reader decides the rest, and this reader is weak on multi-session and
temporal questions even when handed the right sessions. Zep's LongMemEval rows use frontier readers, so the absolute
numbers do not compare across papers; the comparison this table supports
is between retrievers under one reader, which is how the retrieval half of
those systems is measured too. The interned table is
``docs/orgmode/results/longmemeval-s-qa.org`` in this repository.

A tie goes to the newer claim
=============================

Equal scores take one order on the lexical, dense and fused paths: the
newer first write leads, then the field (``atom``, or a card's name) and
the id that sort first. The first write is ``ts``, which a rewrite does
not move. A hit without one, such as a card's paragraph, comes after
every hit that has one. Recall breaks its ties the same way, for the
reason a seat wants: of two claims a question cannot tell apart, the
later was written knowing the earlier. The default score already
leans that way: the half-life on the lexical
ballots lifts the newer of two equal claims, so the tie never argues
with it. ``rank=relevance`` takes age out of the score, not out of
the tie: an older lesson stays in that cut by scoring above the
lookalike. The id makes the order total, so an answer does not depend
on the order its atoms were stored in.

The fuse breaks an equal vote by the order it first met the hits, and
each ballot arrives in this order, so hits tied on every ballot leave
the panel in it. An equal vote between hits that different ballots
ranked goes to the ballot passed first. The ties in
``crates/packset-core/tests/goldens.json`` hold this order across every
path, every voter and every order the atoms are stored in.

What differs in the write path
==============================

Letta, formerly MemGPT (doi:10.48550/arXiv.2310.08560), keeps a core
memory the model edits with tools, and pages blocks in and out of the
context. Its sleep-time compute (doi:10.48550/arXiv.2504.13171) is a
model thinking about a context before the question arrives. The pack
runs no model on a write. The review clock and the consolidation rule
are the passes that move a claim.

Zep's graph (doi:10.48550/arXiv.2501.13956) records when a fact became
true and when the store learned it. A pack claim carries the time it was
written and the window a later claim closes.

Agentic memory, A-MEM (doi:10.48550/arXiv.2502.12110), writes a note with
keywords, tags and links, and a new note can update the context and
attributes of an older one. The pack's links gain weight with use and
lose it with disuse. An old claim is closed, not edited, and the closed
claim keeps its window.

MemoryBank (doi:10.48550/arXiv.2305.10250) forgets on an Ebbinghaus
curve that recall refreshes. The clock in the next section is a power
law, and a forgotten claim is a tombstone that says why.

Generative Agents (doi:10.48550/arXiv.2304.03442) rank by recency,
importance and relevance, and reflection writes new memories. The pack
ranks by a fused panel, with decay as one ballot. A proposal becomes a
claim when a person accepts it, and not before.

HippoRAG (doi:10.48550/arXiv.2405.14831) runs personalized PageRank
over a passage graph. The accurate-retrieval table further down reports
HippoRAG-v2 beside BM25. That table does not measure Letta, agentic
memory, MemoryBank or Generative Agents.

Forgetting is a feature
=======================

|image1|

A claim that is never used should not weigh as much as one that is. The
pack gives every claim a review clock modelled on spaced repetition: a
stability in days, a difficulty, and a due date. Grading a review recalled
grows stability by how overdue the claim was; lapsed halves it. This is
the update rule the Free Spaced Repetition Scheduler (FSRS) fits to millions
of reviews
(doi:10.1145/3534678.3539081), and the retrievability it implies,
``R = (1 + 19/81 * t/S)^(-1/2)``, is a power law of the kind Wixted and
Ebbesen found for human forgetting (doi:10.1111/j.1467-9280.1991.tb00175.x)
and Anderson and Schooler traced to the statistics of the environment
(doi:10.1111/j.1467-9280.1991.tb00174.x). The spacing effect the clock
schedules for is the best replicated result in the memory literature
(Cepeda et al., doi:10.1037/0033-2909.132.3.354); Ebbinghaus's own curve
replicates (doi:10.1371/journal.pone.0120644).

Two consequences. ``due`` lists what a seat is about to forget, and a
sitting starts by reading and grading it. By default (``PACKSET_DECAY=fsrs``) the
same ``R`` scales a search score, so a claim nobody reviews sinks without
vanishing: it floors at a quarter of its weight, and a claim nothing else
answers is still found. Trust rows and cards are exempt; they are weighed,
not recalled. LoCoMo and LongMemEval carry no review history, so the slot cannot be
measured there. A synthetic longitudinal corpus can
(``examples/forgetting.rs``): 300 topics, one claim per topic written in the
first thirty days and recalled whenever its clock came due, three
paraphrases of it written after day 150 and never reviewed, the topic
asked on day 180. The paraphrases share every word with the kept claim.

=============================================== ================ ===========================
ordering                                        kept claim first mean rank of the kept claim
=============================================== ================ ===========================
``off``, lexical only                           0.230            2.49
``on``, fourteen-day half-life on age           0.270            3.74
``fsrs``, retrievability                        0.947            1.05
LRU, newest hit first                           0.000            8.26
keep-testing, the recall path's due-first order 0.000            10.00
=============================================== ================ ===========================

Lexical scoring cannot tell the four apart, so it lands at chance. Recency
prefers the paraphrase written last week. Retrievability prefers the claim
the seat kept using, and loses only where a paraphrase written in the last
day or two carries more retrievability than a kept claim thirty days past
its last review. The recency half-life slot stays off. Retrievability (``fsrs``) is the
default a seat gets; ``PACKSET_DECAY=off`` turns scaling off.

A claim nobody grades still forgets. A review left due past twice its
interval is a review the seat missed, and the writer treats it as one: on
the first write of a day it sweeps the workspace, lapses each such claim
(stability halved, the miss counted) and reschedules it; a lesson never
once recalled and missed three times becomes a tombstone with
``forgotten: neglect``. Preferences, rules, readings, goals, trust rows and personas
lapse but stay. ``packset sweep`` runs the same pass now. This is what
keeps a pack a herd writes into from holding three hundred claims due
with nobody to grade them.

Two orderings the clock competes with sit below the table. LRU, the
newest hit first, is what a cache keeps; it never finds the kept claim.
Keep-testing is the recall path's own order, the due queue ahead of the
cue's neighbourhood; the three paraphrases of every topic were never reviewed and are
due, so they lead and the kept claim is never returned. That order is a
review order, the one ``due`` prints; for retrieval the clock's
value is the retrievability slot above. Recall now bounds the due queue
to a quarter of the budget and to claims that touch the cue, matches a
hint on half its tokens, and ranks a tier by retrievability before
recency, so a herd's hundreds of due claims cannot bury a cue.

Islands
=======

Every claim links to the claims it shares names with, at most eight,
chosen by relative-neighbourhood pruning so a neighbourhood spreads over
the directions a claim is about instead of piling into one. That graph has
natural clusters. ``packset islands`` lists them by label propagation
(doi:10.1103/PhysRevE.76.036106), and ``packset island CUE`` finds the one a
task activates: the top five search hits seed a spread, half the
activation crosses each hop divided by fan-out, two hops, strongest first.
The construction is spreading activation over a semantic network (Collins
and Loftus, doi:10.1037/0033-295X.82.6.407). An island is not a set or a
persona: a set is a slice a person pinned, a persona colours everything,
an island is what one piece of work touches, found from the work itself.

Use shapes the graph. A link carries a weight, 0.5 until something fires
over it. When the seat uses an island, the claims in it fired together:
each pair's weight moves a tenth of the way to one, a pair with no link
gains one, and every other link of a fired claim loses two percent. That is
Hebb's rule with the forgetting term Oja added so weights stay bounded
(doi:10.1007/BF00275687). Activation spreads in proportion to weight, so
the paths a seat walks carry more each time and the ones it never walks
fade toward nothing without being deleted. Weights sit beside the links on
the atom and travel in a handover.

Hubs
====

Islands say what a task touches; hubs say what the pack turns on. A
weighted PageRank over the links (Brin and Page, Computer Networks 30,

#. gives each claim the share of a random

walk that keeps landing on it, and the claims many well-linked claims link
to stand highest. That is the graph's own reading of what matters, before
any query, and the natural list to pin, to review first when the clock is
crowded, or to carry in a handover when the whole pack is too much.

One writer
==========

The store is one Lightning Memory-Mapped Database (LMDB) file and one
process owns it. Two writers on one
file is how a pack ends up with two answers to one question, so a second
``packsetd`` refuses to start. Readers share one parsed snapshot per write,
and a search runs over an index built once per generation. From request to
answer, a query over ten thousand atoms costs tens of milliseconds on
one machine, not the index lookup alone: measured 2026-10-08, release
build, 10k-lesson workspace, persistent HTTP, p50 31 to 64 ms across
queries (query embedding, ``milli``, BM25+ and dense ballots, fusion),
p50 244 ms with the cross-encoder stage; ``status`` on the same pack
answers warm in about a millisecond from the per-generation counts
cache. ``status`` used to re-parse the pack on every call, eighty
milliseconds a status at ten thousand atoms.

The ``hammer`` example measures the write path: N clients, 200 operations
each, three requests an operation. A shared workspace takes every client's
claims, and its last column says what the store holds afterwards against
what was written.

======= ======== ======== ========= ====== =======================================================================================
Clients Requests Wall     Rate      Errors Workspace
======= ======== ======== ========= ====== =======================================================================================
1       600      9.89 s   61 req/s  0      separate
4       2400     20.89 s  115 req/s 0      separate
16      9600     86.18 s  111 req/s 0      separate
32      19200    131.55 s 146 req/s 0      separate
4       2400     15.55 s  154 req/s 0      shared, 799 live + 1 closed of 800
16      9600     105.97 s 91 req/s  0      shared, 3192 live + 8 closed of 3200
32      19200    292.56 s 66 req/s  0      shared, 6382 live + 18 closed of 6400
32      19200    826.18 s 23 req/s  0      shared, 6382 live + 18 closed of 6400 (2026-10-08, a slower container, the same counts)
======= ======== ======== ========= ====== =======================================================================================

A later claim closes the earlier one it rewrites
================================================

A claim that arrives closes the live claim it replaces: one it names in
``supersedes``, a correction sharing an entity, a rewrite of the same
sentence (token Jaccard of at least 0.6), or one that opens with the same
words for at least three and six tenths of the shorter and then says a
different thing, the shape of a fact whose object changed (``The default fuse is Borda`` to ``The default fuse is CombMNZ``, ``Roy Rogers is married to Dale Evans`` to ``... John McVie``, which the set measure misses because the
object is two words). When both claims carry entities they must share
one; a claim without entities is read by its text, since most claims a
seat writes name none, and before that reading the pack of one seat had
closed nothing in a day of lessons. The closed claim keeps its window and
answers an as-of read. ``POST /v1/consolidate`` runs the same rule over what
is held, for a pack filled before the rule or by import, and reports the
pairs before it writes them. The MemoryAgentBench conflict-resolution rows
measure this rule on public data: a list of facts where a later one
overwrites an earlier one about the same subject. At 262K, scored per
source as the paper scores it, the fused live panel answers 0.395 of
the questions (95% CI 0.350 to 0.440) and the lexical ballot answers
0.240. The published rows on this split are BM25 0.255 and HippoRAG-v2
0.295, each with a GPT-4o-mini reader. The lexical ballot is under both.
The fused live panel uses a seven-billion-parameter reader.

The same benchmark's accurate retrieval is the four-source mean. Lexical
job 11759, with a seven-billion-parameter reader, answers 0.568 of the
questions (95% CI 0.530 to 0.605). That is below the published BM25 row
of 0.605 and below HippoRAG-v2 at 0.651, both with a GPT-4o-mini reader.
The scorer and verdict files for these rows are private; I share them on
request.

Trust is memory too
===================

A ``trust`` atom is one weighted edge of an influence graph: who listens to
whom, and how much. It carries the same validity window and supersession
as any claim, cites the deeds behind it, and travels in a handover. The
seat reads the live rows into a DeGroot or Friedkin-Johnsen settle, and
reweighs voters by what turned out right. The pack stores the rows; it
settles nothing.

Where the stack joins
=====================

A claim may cite a deed accession. The deed store holds the bytes and the
log that covers them; the tracker cites the same accession on a node. ``accessions`` and
``citers`` are the two directions of that join, and neither store opens the
other. The seat, ``ljos``, composes them.

.. |image1| image:: _static/memory.svg
   :width: 100.0%
