.. title:: In the seat

:description: How packset works beside the other programs of a seat.

.. _in-the-seat-1:

In the seat
===========

A seat is one person or agent at work on one machine, with its memory and its
tasks. `ljos <https://leidarljos.github.io>`__ is the command for a seat. It calls the programs below, this one
among them, and each answers one question:

============================================= ============== =============================================================
Question                                      Crate          Site
============================================= ============== =============================================================
What did the human freeze?                    cards (files)  `cards <https://leidarljos.github.io/handbook/cards/>`__
What does this seat know, standing?           packset        `packset <https://leidarljos.github.io/packset/>`__
What did this unit produce?                   deedar         `deedar <https://leidarljos.github.io/deedar/>`__
What does this node stand on, and who agrees? tracker        `tracker site <https://vissue.rgoswami.me>`__
What is this session handing out?             claimdag       `claimdag <https://leidarljos.github.io/claimdag/>`__
Who agrees, weighted?                         ljos-consensus `consensus <https://leidarljos.github.io/consensus/>`__
May this argv run?                            ljos-policyd   `ljos-policyd <https://leidarljos.github.io/ljos-policyd/>`__
============================================= ============== =============================================================

``ljos sitting TICKET`` starts work on a ticket: it takes the claim and prints
what these programs know about it. ``ljos finish TICKET`` stores the lesson and
hands the claim back. The ticket stays open until the tracker closes it. A
deed is the record of one product: a ticket names it, and the bytes stay in
deedar.

``ljos sitting`` works without the encoder. Search then ranks by words, and
``ljos doctor`` reports ``embedder.available`` as false.

`First write <https://leidarljos.github.io/docs/start/>`__ and `Sit <https://leidarljos.github.io/docs/sit/>`__ show each command with its output.
