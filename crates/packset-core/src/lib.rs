//! Store-agnostic packset algorithms.
//!
//! Host merge is a named fuse then diversify then decay panel.
//! Default fuse is CombMNZ. Reciprocal Rank Fusion, CombSUM, Borda,
//! Dowdall, Kemeny-Young, Schulze, Copeland, and Tideman are named
//! fuse voters. Borda is optional. Default diversify is MMR.
//! A Determinantal Point Process is a named diversify voter.
//! Default decay is FSRS. The host reads `PACKSET_FUSE`,
//! `PACKSET_DIVERSIFY`, and `PACKSET_DECAY`. Clients do not
//! choose this.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

pub mod atom;
pub mod bm25;
pub mod borda;
pub mod cheap;
pub mod clock;
pub mod comb;
pub mod copeland;
pub mod decay;
pub mod dowdall;
pub mod dpp;
pub mod extract;
pub mod home;
pub mod identity;
pub mod island;
pub mod jury;
pub mod kemeny;
pub mod mab;
pub mod mmr;
pub mod pack;
#[rustfmt::skip]
#[allow(
    clippy::all,
    clippy::pedantic,
    dead_code,
    unused_imports,
    unused_parens
)]
pub mod packset_capnp;
pub mod panel;
pub mod paper_a;
pub mod prose;
pub mod recall;
pub mod record;
pub mod rrf;
pub mod schulze;
pub mod search;
pub mod set_name;
pub mod tideman;
pub mod wire;

pub use atom::{entity_jaccard, is_due, is_live, is_live_at, SCHEMA as ATOM_SCHEMA};
pub use borda::{borda_merge, Ballot};
pub use cheap::{allowed as cheap_allowed, CheapJob, CheapWhen};
pub use clock::utcnow;
pub use comb::{
    combmnz_merge, combsum_merge, convex_merge, convex_merge_weighted, dbsf_merge, ScoredBallot,
};
pub use copeland::copeland_merge;
pub use decay::{
    fsrs6_next_stability, fsrs6_same_day_stability, retrievability_fsrs6,
    retrievability_fsrs6_with, temporal_decay, Fsrs6Params,
};
pub use dowdall::dowdall_merge;
pub use dpp::dpp_rerank;
pub use extract::{admit_seat_write, claim_from_user, is_tool_dump, SeatWrite};
pub use identity::{normalize_remote, workspace_slug};
pub use island::{ppr_activate, PPR_DAMPING, PPR_MAX_ITER, PPR_TOL};
pub use jury::may_report;
pub use kemeny::kemeny_merge;
pub use mab::{ProtocolReport, COMPETENCIES as MAB_COMPETENCIES};
pub use mmr::mmr_rerank;
pub use pack::{budget_pack, BudgetItem, PackedBudget};
pub use panel::{shipped_panel_report, Decay, Diversify, Fuse, Panel, UnknownVoter};
pub use paper_a::{PaperATable, BENCHES as PAPER_A_BENCHES};
pub use prose::{refuse as prose_refuse, ProseError, Role as ProseRole};
pub use record::{validate, AtomError};
pub use rrf::rrf_merge;
pub use schulze::schulze_merge;
pub use tideman::ranked_pairs_merge;
