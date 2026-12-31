//! CombSUM / CombMNZ score fusion.
//!
//! Each list is min-max normalized. CombSUM sums those values; a
//! missing list contributes 0. CombMNZ multiplies the sum by the
//! number of lists that retrieved the id.
//!
//! Fox, Shaw, Combination of Multiple Searches, TREC-2, 1993.
//! doi:10.6028/nist.sp.500-215.vt
//! Lee, Analyses of multiple evidence combination, SIGIR 1997.
//! doi:10.1145/258525.258587
//! Montague, Aslam, Relevance score normalization for metasearch,
//! CIKM 2001. doi:10.1145/502585.502657

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// One scored list. The f64 is the raw score; order is first-seen only.
pub type ScoredBallot<T> = Vec<(T, f64)>;

enum Comb {
    Sum,
    Mnz,
}

/// Merge scored lists by CombSUM. Ties break by first-seen id order.
pub fn combsum_merge<T>(ballots: &[ScoredBallot<T>]) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    comb_merge(ballots, Comb::Sum)
}

/// Merge scored lists by CombMNZ. Ties break by first-seen id order.
pub fn combmnz_merge<T>(ballots: &[ScoredBallot<T>]) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    comb_merge(ballots, Comb::Mnz)
}

/// Distribution-Based Score Fusion (DBSF): normalizes each list around its
/// mean and standard deviation, clamping scores to `[mean - 3*std, mean + 3*std]`
/// mapped linearly onto `[0, 1]`, then sums across lists.
///
/// Unlike min-max normalization, a single outlier score in one list cannot
/// collapse the remaining candidates toward zero. Ties break by first-seen
/// id order.
pub fn dbsf_merge<T>(ballots: &[ScoredBallot<T>]) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    if ballots.is_empty() {
        return Vec::new();
    }
    let mut scores: HashMap<T, rgsafemath_core::ReproAcc> = HashMap::new();
    let mut first_seen: Vec<T> = Vec::new();
    for ballot in ballots {
        for (id, norm) in normalize_dbsf(ballot) {
            if !scores.contains_key(&id) {
                first_seen.push(id.clone());
            }
            scores.entry(id).or_default().add(norm);
        }
    }
    let final_scores: HashMap<T, f64> = scores
        .into_iter()
        .map(|(id, acc)| (id, acc.finalize()))
        .collect();
    let mut ranked = first_seen;
    ranked.sort_by(|a, b| final_scores[b].total_cmp(&final_scores[a]));
    ranked
}

/// Convex Combination score fusion with uniform weights across lists
/// (Bruch et al., ACM TOIS 2023, doi:10.1145/3596512).
///
/// Each list is min-max normalized onto `[0, 1]` and combined with equal
/// simplex weights `1 / m` (using `weights = &[1.0; m]`). Unlike rank-only
/// fusion, convex combination preserves score margins across hybrid lexical
/// and dense retrievers. Ties break by first-seen id order.
pub fn convex_merge<T>(ballots: &[ScoredBallot<T>]) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    if ballots.is_empty() {
        return Vec::new();
    }
    let weights = vec![1.0 / ballots.len() as f64; ballots.len()];
    convex_merge_weighted(ballots, &weights)
}

/// Weighted Convex Combination score fusion (Bruch et al., ACM TOIS 2023,
/// doi:10.1145/3596512). Non-negative finite weights are normalized onto the
/// simplex; if all weights are zero or missing, falls back to uniform weights.
pub fn convex_merge_weighted<T>(ballots: &[ScoredBallot<T>], weights: &[f64]) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    if ballots.is_empty() {
        return Vec::new();
    }
    let raw_w: Vec<f64> = (0..ballots.len())
        .map(|i| {
            weights
                .get(i)
                .copied()
                .filter(|w| w.is_finite() && *w >= 0.0)
                .unwrap_or(0.0)
        })
        .collect();
    let total_w = rgsafemath_core::repro_sum(&raw_w);
    let norm_w: Vec<f64> = if total_w > 0.0 {
        raw_w.into_iter().map(|w| w / total_w).collect()
    } else {
        vec![1.0 / ballots.len() as f64; ballots.len()]
    };

    let mut scores: HashMap<T, rgsafemath_core::ReproAcc> = HashMap::new();
    let mut first_seen: Vec<T> = Vec::new();
    for (ballot, w) in ballots.iter().zip(norm_w) {
        if w == 0.0 {
            continue;
        }
        for (id, norm) in normalize_list(ballot) {
            if !scores.contains_key(&id) {
                first_seen.push(id.clone());
            }
            scores.entry(id).or_default().add_prod(w, norm);
        }
    }
    let final_scores: HashMap<T, f64> = scores
        .into_iter()
        .map(|(id, acc)| (id, acc.finalize()))
        .collect();
    let mut ranked = first_seen;
    ranked.sort_by(|a, b| final_scores[b].total_cmp(&final_scores[a]));
    ranked
}

fn normalize_dbsf<T>(ballot: &ScoredBallot<T>) -> Vec<(T, f64)>
where
    T: Clone + Eq + Hash,
{
    let mut seen = HashSet::new();
    let mut items: Vec<(T, f64)> = Vec::new();
    for (id, raw) in ballot {
        if !raw.is_finite() || !seen.insert(id.clone()) {
            continue;
        }
        items.push((id.clone(), *raw));
    }
    if items.is_empty() {
        return Vec::new();
    }
    let n = items.len() as f64;
    let raw_scores: Vec<f64> = items.iter().map(|(_, s)| *s).collect();
    let stats = rgsafemath_core::welford_stats(&raw_scores);
    let mean = stats.mean;
    let std = (stats.m2 / n).sqrt();
    if std <= 1e-12 {
        return items.into_iter().map(|(id, _)| (id, 0.5)).collect();
    }
    let lo = mean - 3.0 * std;
    let hi = mean + 3.0 * std;
    let span = hi - lo;
    items
        .into_iter()
        .map(|(id, s)| (id, ((s - lo) / span).clamp(0.0, 1.0)))
        .collect()
}

fn comb_merge<T>(ballots: &[ScoredBallot<T>], kind: Comb) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    if ballots.is_empty() {
        return Vec::new();
    }
    let mut scores: HashMap<T, rgsafemath_core::ReproAcc> = HashMap::new();
    let mut support: HashMap<T, usize> = HashMap::new();
    let mut first_seen: Vec<T> = Vec::new();
    for ballot in ballots {
        for (id, norm) in normalize_list(ballot) {
            if !scores.contains_key(&id) {
                first_seen.push(id.clone());
            }
            scores.entry(id.clone()).or_default().add(norm);
            *support.entry(id).or_insert(0) += 1;
        }
    }
    let mut final_scores: HashMap<T, f64> = scores
        .into_iter()
        .map(|(id, acc)| (id, acc.finalize()))
        .collect();
    if matches!(kind, Comb::Mnz) {
        for (id, score) in final_scores.iter_mut() {
            *score *= *support.get(id).unwrap_or(&0) as f64;
        }
    }
    let mut ranked = first_seen;
    ranked.sort_by(|a, b| final_scores[b].total_cmp(&final_scores[a]));
    ranked
}

fn normalize_list<T>(ballot: &ScoredBallot<T>) -> Vec<(T, f64)>
where
    T: Clone + Eq + Hash,
{
    let mut seen = HashSet::new();
    let mut items: Vec<(T, f64)> = Vec::new();
    for (id, raw) in ballot {
        if !raw.is_finite() || !seen.insert(id.clone()) {
            continue;
        }
        items.push((id.clone(), *raw));
    }
    if items.is_empty() {
        return Vec::new();
    }
    let min = items.iter().map(|(_, s)| *s).fold(f64::INFINITY, f64::min);
    let max = items
        .iter()
        .map(|(_, s)| *s)
        .fold(f64::NEG_INFINITY, f64::max);
    let span = max - min;
    if span == 0.0 {
        return items.into_iter().map(|(id, _)| (id, 1.0)).collect();
    }
    items
        .into_iter()
        .map(|(id, s)| (id, (s - min) / span))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combsum_two_lists_tie_after_minmax() {
        let a = vec![("x", 1.0), ("y", 0.2)];
        let b = vec![("x", 0.1), ("y", 0.9)];
        let out = combsum_merge(&[a, b]);
        // After min-max: x = 1+0, y = 0+1. Tie, first-seen x.
        assert_eq!(out, vec!["x", "y"]);
    }

    #[test]
    fn combmnz_lifts_double_hit_over_single_list_champion() {
        let a = vec![("c", 1.0), ("d", 0.4), ("low", 0.0)];
        let b = vec![("hi", 1.0), ("d", 0.25), ("lo", 0.0)];
        // CombSUM: c = 1.0, d = 0.4+0.25 = 0.65. Champion stays first.
        let sum = combsum_merge(&[a.clone(), b.clone()]);
        assert_eq!(sum[0], "c");
        // CombMNZ: c = 1.0*1, d = 0.65*2 = 1.30. Support lifts d.
        let mnz = combmnz_merge(&[a, b]);
        assert_eq!(mnz[0], "d");
    }

    #[test]
    fn missing_list_is_zero() {
        let a = vec![("only", 1.0), ("pad", 0.0)];
        let b: ScoredBallot<&str> = vec![];
        let out = combsum_merge(&[a, b]);
        assert_eq!(out[0], "only");
    }

    #[test]
    fn dbsf_resists_single_list_outlier_collapse() {
        // List A has an extreme outlier (`spike`), compressing `good` to ~0.008
        // under min-max; list B has `good` as a strong consensus hit behind a
        // list-B-only item. CombSUM lets the outlier beat `good`, whereas DBSF
        // preserves `good`'s bulk score in A so consensus lifts `good` to rank 0.
        let a = vec![
            ("spike", 1000.0),
            ("good", 10.0),
            ("m1", 9.0),
            ("m2", 8.0),
            ("m3", 7.0),
            ("m4", 6.0),
            ("m5", 5.0),
            ("m6", 4.0),
            ("m7", 3.0),
            ("m8", 2.0),
        ];
        let b = vec![("b_only", 1.0), ("good", 0.85), ("m1", 0.1), ("m2", 0.0)];
        let sum = combsum_merge(&[a.clone(), b.clone()]);
        assert_ne!(
            sum[0], "good",
            "min-max should be collapsed by outlier: {sum:?}"
        );
        let out = dbsf_merge(&[a, b]);
        assert_eq!(out[0], "good", "{out:?}");
    }

    #[test]
    fn convex_weighted_respects_simplex_alpha() {
        let lex = vec![("lex_top", 10.0), ("dense_top", 1.0), ("low", 0.0)];
        let dense = vec![("dense_top", 0.99), ("lex_top", 0.10), ("low", 0.0)];
        // Heavy weight on dense lifts dense_top; heavy weight on lex lifts lex_top.
        let dense_heavy = convex_merge_weighted(&[lex.clone(), dense.clone()], &[0.2, 0.8]);
        assert_eq!(dense_heavy[0], "dense_top");
        let lex_heavy = convex_merge_weighted(&[lex.clone(), dense.clone()], &[0.8, 0.2]);
        assert_eq!(lex_heavy[0], "lex_top");
        // Uniform convex merge agrees with CombSUM ordering.
        assert_eq!(
            convex_merge(&[lex.clone(), dense.clone()]),
            combsum_merge(&[lex, dense])
        );
    }
}
