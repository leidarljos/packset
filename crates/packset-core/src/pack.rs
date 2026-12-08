//! Submodular budgeted context packing.
//!
//! Selects a subset of ranked items within a token budget by maximizing a
//! monotone submodular objective combining relevance and unique token coverage:
//!
//! `F(S) = lambda * sum_{i in S} rel'(i) + (1 - lambda) * (|U(S)| / |U(V)|)`
//!
//! where `rel'(i)` is normalized relevance summing to at most 1 across all
//! candidates and `U(S)` is the union of tokens covered by selected items.
//!
//! Under arbitrary item token costs `c_i`, runs the classic two-pass greedy
//! knapsack algorithm (Leskovec et al., KDD 2007,
//! doi:10.1145/1281192.1281239; Lin and Bilmes, ACL 2011): one pass maximizing
//! marginal gain per unit cost `delta_F / c_i`, and one pass maximizing raw
//! marginal gain `delta_F`, returning whichever achieves higher objective
//! value. This guarantees at least `0.5 * (1 - 1/e)` of the NP-hard optimal
//! budgeted coverage while preserving high relevance and preventing long,
//! redundant items from starving concise complementary memories.

use std::collections::HashMap;

use crate::mmr::Ranked;

/// One candidate item with an explicit token cost.
#[derive(Clone, Debug)]
pub struct BudgetItem {
    pub ranked: Ranked,
    /// Estimated token cost of including this item (clamped to >= 1).
    pub cost: usize,
}

impl BudgetItem {
    /// Construct a `BudgetItem`, clamping zero cost to 1 so density is finite.
    #[must_use]
    pub fn new(ranked: Ranked, cost: usize) -> Self {
        Self {
            ranked,
            cost: cost.max(1),
        }
    }

    /// Estimate token cost from raw text length (`ceil(chars / 4)`, min 1).
    #[must_use]
    pub fn estimate_tokens(text: &str) -> usize {
        text.chars().count().div_ceil(4).max(1)
    }
}

/// Output of [`budget_pack`].
#[derive(Clone, Debug, PartialEq)]
pub struct PackedBudget {
    /// Selected item ids in selection order.
    pub ids: Vec<String>,
    /// Total token cost of selected items (`<= budget`, unless empty).
    pub used_tokens: usize,
    /// Value of the monotone submodular objective `F(S)`.
    pub objective: f64,
    /// Fraction of unique candidate tokens covered by `ids`, in `[0, 1]`.
    pub token_coverage: f64,
}

/// Pack `items` into `budget_tokens` maximizing `lambda * relevance + (1 - lambda) * coverage`.
///
/// `lambda` is clamped to `[0.0, 1.0]`. Passing `budget_tokens == 0` returns
/// an empty pack.
#[must_use]
pub fn budget_pack(items: &[BudgetItem], budget_tokens: usize, lambda: f64) -> PackedBudget {
    if items.is_empty() || budget_tokens == 0 {
        return PackedBudget {
            ids: Vec::new(),
            used_tokens: 0,
            objective: 0.0,
            token_coverage: 0.0,
        };
    }

    let lambda = if lambda.is_finite() {
        lambda.clamp(0.0, 1.0)
    } else {
        0.5
    };

    // Normalize non-negative relevance onto [0, 1] and divide by total mass
    // so both relevance and coverage live on a comparable [0, 1] scale.
    let min_rel = items
        .iter()
        .map(|it| it.ranked.rel)
        .filter(|r| r.is_finite())
        .fold(f64::INFINITY, f64::min);
    let max_rel = items
        .iter()
        .map(|it| it.ranked.rel)
        .filter(|r| r.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let raw_rels: Vec<f64> =
        if !min_rel.is_finite() || !max_rel.is_finite() || (max_rel - min_rel).abs() <= 1e-12 {
            vec![1.0; items.len()]
        } else {
            let span = max_rel - min_rel;
            items
                .iter()
                .map(|it| {
                    let r = if it.ranked.rel.is_finite() {
                        it.ranked.rel
                    } else {
                        min_rel
                    };
                    // Keep a tiny positive floor so the minimum-relevance item can
                    // still contribute if it adds coverage or budget remains.
                    0.05 + 0.95 * ((r - min_rel) / span)
                })
                .collect()
        };
    let rel_sum: f64 = raw_rels.iter().sum::<f64>().max(1e-12);
    let norm_rels: Vec<f64> = raw_rels.into_iter().map(|r| r / rel_sum).collect();

    // Intern tokens once to dense usize indices so coverage accounting is O(1)
    // bit/bool checks with zero string hashing inside the greedy loop.
    let mut vocab: HashMap<&str, usize> = HashMap::new();
    let mut item_toks: Vec<Vec<usize>> = Vec::with_capacity(items.len());
    for item in items {
        let mut toks: Vec<usize> = Vec::with_capacity(item.ranked.tokens.len());
        for t in &item.ranked.tokens {
            let next_id = vocab.len();
            let id = *vocab.entry(t.as_str()).or_insert(next_id);
            toks.push(id);
        }
        toks.sort_unstable();
        toks.dedup();
        item_toks.push(toks);
    }
    let total_vocab = vocab.len();
    let costs: Vec<usize> = items.iter().map(|it| it.cost.max(1)).collect();

    let density = greedy_pass(
        items,
        &norm_rels,
        &item_toks,
        &costs,
        total_vocab,
        budget_tokens,
        lambda,
        true,
    );
    let unit = greedy_pass(
        items,
        &norm_rels,
        &item_toks,
        &costs,
        total_vocab,
        budget_tokens,
        lambda,
        false,
    );

    if density.objective >= unit.objective {
        density
    } else {
        unit
    }
}

#[allow(clippy::too_many_arguments)]
fn greedy_pass(
    items: &[BudgetItem],
    norm_rels: &[f64],
    item_toks: &[Vec<usize>],
    costs: &[usize],
    total_vocab: usize,
    budget_tokens: usize,
    lambda: f64,
    by_density: bool,
) -> PackedBudget {
    let n = items.len();
    let mut chosen = vec![false; n];
    let mut covered = vec![false; total_vocab];
    let mut covered_count = 0usize;
    let mut selected: Vec<usize> = Vec::new();
    let mut used = 0usize;
    let mut obj = 0.0_f64;

    loop {
        let remaining = budget_tokens.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_key = f64::NEG_INFINITY;
        let mut best_gain = 0.0_f64;

        for i in 0..n {
            if chosen[i] || costs[i] > remaining {
                continue;
            }
            let new_toks = item_toks[i].iter().filter(|&&t| !covered[t]).count();
            let cov_gain = if total_vocab > 0 {
                new_toks as f64 / total_vocab as f64
            } else {
                0.0
            };
            let gain = lambda * norm_rels[i] + (1.0 - lambda) * cov_gain;
            let key = if by_density {
                gain / costs[i] as f64
            } else {
                gain
            };
            if key > best_key + 1e-15 {
                best_key = key;
                best_gain = gain;
                best_idx = Some(i);
            }
        }

        let Some(pick) = best_idx else {
            break;
        };
        chosen[pick] = true;
        selected.push(pick);
        used += costs[pick];
        obj += best_gain;
        for &t in &item_toks[pick] {
            if !covered[t] {
                covered[t] = true;
                covered_count += 1;
            }
        }
    }

    let token_coverage = if total_vocab > 0 {
        covered_count as f64 / total_vocab as f64
    } else {
        1.0
    };

    PackedBudget {
        ids: selected
            .into_iter()
            .map(|i| items[i].ranked.id.clone())
            .collect(),
        used_tokens: used,
        objective: obj,
        token_coverage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(id: &str, rel: f64, words: &[&str], cost: usize) -> BudgetItem {
        BudgetItem::new(
            Ranked {
                id: id.into(),
                rel,
                tokens: words.iter().map(|s| (*s).to_string()).collect(),
            },
            cost,
        )
    }

    #[test]
    fn budget_pack_prefers_concise_diverse_items_over_bloated_duplicate() {
        let items = vec![
            mk("giant_dup", 0.95, &["alpha", "beta"], 90),
            mk("concise_a", 0.90, &["alpha", "beta"], 30),
            mk("concise_b", 0.85, &["gamma", "delta"], 30),
            mk("concise_c", 0.80, &["epsilon", "zeta"], 30),
        ];
        let packed = budget_pack(&items, 90, 0.5);
        assert_eq!(packed.used_tokens, 90);
        assert_eq!(packed.ids.len(), 3, "{packed:?}");
        assert!(!packed.ids.contains(&"giant_dup".to_string()));
        assert!((packed.token_coverage - 1.0).abs() < 1e-12);
    }

    #[test]
    fn two_pass_beats_pure_density_when_one_large_item_dominates() {
        // Classic knapsack edge case: a cheap low-value item vs one item
        // that fills the entire budget with far higher total gain.
        let items = vec![
            mk("tiny", 0.1, &["a"], 1),
            mk("full", 10.0, &["b", "c", "d", "e", "f"], 100),
        ];
        let packed = budget_pack(&items, 100, 0.5);
        assert_eq!(packed.ids, vec!["full"]);
        assert_eq!(packed.used_tokens, 100);
    }

    #[test]
    fn empty_or_zero_budget_returns_empty() {
        let items = vec![mk("a", 1.0, &["x"], 10)];
        assert!(budget_pack(&items, 0, 0.5).ids.is_empty());
        assert!(budget_pack(&[], 100, 0.5).ids.is_empty());
    }
}
