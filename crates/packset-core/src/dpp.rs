//! Determinantal Point Process after fuse.
//!
//! Diversify slot. Score of a set S is det(L_S) with
//! L_ij = rel_i * rel_j * sim_ij. sim is token Jaccard.
//! Greedy MAP inference adds the item that most increases det, using
//! incremental Cholesky updates in O(n * k^2) time rather than O(n * k^4)
//! submatrix determinants.
//!
//! Kulesza, Taskar, Determinantal Point Processes for Machine
//! Learning, 2012. doi:10.1561/2200000044
//! Chen, Zhang, Zhou, Fast Greedy MAP Inference for Determinantal Point
//! Process to Improve Recommendation Diversity, NeurIPS 2018.

use crate::mmr::Ranked;

/// Jaccard of two sorted, duplicate-free token slices in one linear pass.
fn sorted_jaccard(a: &[&str], b: &[&str]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let mut inter = 0usize;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let uni = a.len() + b.len() - inter;
    if uni == 0 {
        0.0
    } else {
        inter as f64 / uni as f64
    }
}

/// Rerank by greedy MAP of a quality-diversity DPP. `k` is the keep count.
pub fn dpp_rerank(items: &[Ranked], k: usize) -> Vec<String> {
    if items.is_empty() || k == 0 {
        return Vec::new();
    }
    let n = items.len();
    let keep = k.min(n);
    if n < 2 {
        return items.iter().take(keep).map(|i| i.id.clone()).collect();
    }

    // Flatten and sort every candidate's token set once, avoiding O(n^2)
    // temporary HashSet allocations during kernel construction.
    let mut arena: Vec<&str> = Vec::with_capacity(items.iter().map(|i| i.tokens.len()).sum());
    let mut bounds: Vec<(usize, usize)> = Vec::with_capacity(n);
    for item in items {
        let start = arena.len();
        arena.extend(item.tokens.iter().map(String::as_str));
        arena[start..].sort_unstable();
        bounds.push((start, arena.len()));
    }
    let tokens = |i: usize| &arena[bounds[i].0..bounds[i].1];
    let rel_of = |i: usize| {
        let rel = items[i].rel;
        if rel.is_finite() {
            rel
        } else {
            0.0
        }
    };

    // Row-major symmetric PSD kernel L_ij = rel_i * rel_j * Jaccard(T_i, T_j).
    let mut kernel = vec![0.0_f64; n * n];
    for i in 0..n {
        let ti = tokens(i);
        let ri = rel_of(i);
        let diag_sim = if ti.is_empty() { 0.0 } else { 1.0 };
        kernel[i * n + i] = ri * ri * diag_sim;
        for j in (i + 1)..n {
            let v = ri * rel_of(j) * sorted_jaccard(ti, tokens(j));
            kernel[i * n + j] = v;
            kernel[j * n + i] = v;
        }
    }

    // Incremental Cholesky factor C (rows indexed by item, columns by step):
    // marginal determinant gain of adding item i is d2[i] = L_ii - ||C_i||^2.
    let mut d2: Vec<f64> = (0..n).map(|i| kernel[i * n + i]).collect();
    let mut c_mat = vec![0.0_f64; n * keep];
    let mut chosen = vec![false; n];
    let mut selected: Vec<usize> = Vec::with_capacity(keep);
    let mut singular = false;

    for step in 0..keep {
        if singular {
            // Once det(L_S) == 0, every extension has determinant 0; preserve
            // the original tie-break of picking the earliest remaining item.
            if let Some(first) = (0..n).find(|&i| !chosen[i]) {
                chosen[first] = true;
                selected.push(first);
            }
            continue;
        }

        let mut best = usize::MAX;
        let mut best_gain = f64::NEG_INFINITY;
        for i in 0..n {
            if chosen[i] {
                continue;
            }
            let gain = if d2[i] > 1e-15 { d2[i] } else { 0.0 };
            if gain > best_gain {
                best_gain = gain;
                best = i;
            }
        }
        if best == usize::MAX {
            break;
        }
        chosen[best] = true;
        selected.push(best);

        if !best_gain.is_finite() || best_gain <= 1e-15 {
            singular = true;
            continue;
        }

        let inv_d = 1.0 / best_gain.sqrt();
        let best_row_c = best * keep;
        let best_row_k = best * n;
        for i in 0..n {
            if chosen[i] {
                continue;
            }
            let row_c = i * keep;
            let mut dot = 0.0_f64;
            for s in 0..step {
                dot += c_mat[best_row_c + s] * c_mat[row_c + s];
            }
            let e_i = (kernel[best_row_k + i] - dot) * inv_d;
            c_mat[row_c + step] = e_i;
            d2[i] -= e_i * e_i;
        }
    }

    selected.into_iter().map(|i| items[i].id.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmr::mmr_rerank;

    fn keep_dup_other() -> Vec<Ranked> {
        vec![
            Ranked {
                id: "keep".into(),
                rel: 1.0,
                tokens: ["review", "open", "repro"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            Ranked {
                id: "dup".into(),
                rel: 0.55,
                tokens: ["review", "open", "repro"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            Ranked {
                id: "other".into(),
                rel: 0.5,
                tokens: ["pin", "zircon", "index"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
        ]
    }

    fn three_near_dup_and_novel() -> Vec<Ranked> {
        vec![
            Ranked {
                id: "dup_a".into(),
                rel: 1.0,
                tokens: ["review", "open", "repro"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            Ranked {
                id: "dup_b".into(),
                rel: 0.9,
                tokens: ["review", "open", "repro", "extra"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            Ranked {
                id: "dup_c".into(),
                rel: 0.8,
                tokens: ["review", "open", "repro", "other"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            Ranked {
                id: "novel".into(),
                rel: 0.7,
                tokens: ["pin", "zircon", "index"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
        ]
    }

    #[test]
    fn dpp_after_borda_puts_other_before_dup() {
        let items = keep_dup_other();
        let reranked = dpp_rerank(&items, items.len());
        assert_eq!(reranked, vec!["keep", "other", "dup"]);
    }

    #[test]
    fn three_near_dup_prefers_novel_over_mmr() {
        let items = three_near_dup_and_novel();
        let mmr = mmr_rerank(&items, 0.7);
        let dpp = dpp_rerank(&items, items.len());
        assert_eq!(mmr, vec!["dup_a", "dup_b", "dup_c", "novel"]);
        assert_ne!(dpp, mmr);
        assert_eq!(dpp, vec!["dup_a", "novel", "dup_b", "dup_c"]);
    }

    #[test]
    fn keep_count_truncates() {
        let items = three_near_dup_and_novel();
        assert_eq!(dpp_rerank(&items, 2), vec!["dup_a", "novel"]);
        assert!(dpp_rerank(&items, 0).is_empty());
    }

    /// Reference O(n k^4) greedy MAP DPP via explicit submatrix determinants,
    /// to prove the O(n k^2) incremental Cholesky implementation produces the
    /// exact same selection order.
    fn ref_dpp_rerank(items: &[Ranked], keep: usize) -> Vec<String> {
        let n = items.len();
        let target = keep.min(n);
        if target == 0 {
            return Vec::new();
        }
        let jaccard = |sa: &std::collections::HashSet<String>,
                       sb: &std::collections::HashSet<String>|
         -> f64 {
            if sa.is_empty() && sb.is_empty() {
                return 0.0;
            }
            let inter = sa.intersection(sb).count();
            let uni = sa.len() + sb.len() - inter;
            if uni == 0 {
                0.0
            } else {
                inter as f64 / uni as f64
            }
        };
        let det = |mut m: Vec<Vec<f64>>| -> f64 {
            let sz = m.len();
            let mut out = 1.0_f64;
            for col in 0..sz {
                let mut pivot = col;
                for row in (col + 1)..sz {
                    if m[row][col].abs() > m[pivot][col].abs() {
                        pivot = row;
                    }
                }
                if m[pivot][col].abs() <= 1e-15 {
                    return 0.0;
                }
                if pivot != col {
                    m.swap(col, pivot);
                    out = -out;
                }
                let diag = m[col][col];
                out *= diag;
                for row in (col + 1)..sz {
                    let f = m[row][col] / diag;
                    let (top, bot) = m.split_at_mut(row);
                    let pivot_row = &top[col];
                    for (dst, &src) in bot[0][(col + 1)..sz]
                        .iter_mut()
                        .zip(&pivot_row[(col + 1)..sz])
                    {
                        *dst -= f * src;
                    }
                }
            }
            out
        };
        let mut l = vec![vec![0.0_f64; n]; n];
        for i in 0..n {
            let qi = items[i].rel;
            let diag_sim = if items[i].tokens.is_empty() { 0.0 } else { 1.0 };
            l[i][i] = qi * qi * diag_sim;
            for j in (i + 1)..n {
                let qj = items[j].rel;
                let v = qi * qj * jaccard(&items[i].tokens, &items[j].tokens);
                l[i][j] = v;
                l[j][i] = v;
            }
        }
        let mut picked: Vec<usize> = Vec::with_capacity(target);
        let mut rest: Vec<usize> = (0..n).collect();
        while picked.len() < target {
            let mut best = rest[0];
            let mut best_det = f64::NEG_INFINITY;
            for &cand in &rest {
                let mut sub = picked.clone();
                sub.push(cand);
                let mat: Vec<Vec<f64>> = sub
                    .iter()
                    .map(|&r| sub.iter().map(|&c| l[r][c]).collect())
                    .collect();
                let d = det(mat);
                if d > best_det {
                    best_det = d;
                    best = cand;
                }
            }
            picked.push(best);
            rest.retain(|&i| i != best);
        }
        picked.into_iter().map(|i| items[i].id.clone()).collect()
    }

    #[test]
    fn incremental_cholesky_matches_exact_determinant_reference() {
        const WORDS: &[&str] = &[
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
        ];
        let mut state = 0x1234_5678_9ABC_DEF0_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let items: Vec<Ranked> = (0..24)
            .map(|i| {
                let len = 2 + (next() % 5) as usize;
                let tokens = (0..len)
                    .map(|_| WORDS[(next() % WORDS.len() as u64) as usize].to_string())
                    .collect();
                Ranked {
                    id: format!("item-{i:02}"),
                    rel: 1.0 - (i as f64) * 0.035,
                    tokens,
                }
            })
            .collect();
        for keep in [1, 5, 12, 24] {
            assert_eq!(dpp_rerank(&items, keep), ref_dpp_rerank(&items, keep));
        }
    }

    #[test]
    fn a_non_finite_relevance_does_not_panic_and_loses_to_a_real_one() {
        let items = vec![
            Ranked {
                id: "nan".into(),
                rel: f64::NAN,
                tokens: ["review", "open"].into_iter().map(str::to_string).collect(),
            },
            Ranked {
                id: "ok".into(),
                rel: 1.0,
                tokens: ["pin", "zircon"].into_iter().map(str::to_string).collect(),
            },
        ];
        assert_eq!(dpp_rerank(&items, 2), vec!["ok", "nan"]);
        assert!(dpp_rerank(&[], 3).is_empty());
    }
}
