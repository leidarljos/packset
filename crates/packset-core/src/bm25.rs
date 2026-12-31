//! BM25, BM25+ and Dirichlet query likelihood over the pack, with postings.
//! A document carrying no query term scores nothing, so the index answers
//! from the postings rather than a scan.
//! The idf and the saturation term are also free functions, for a caller
//! that keeps its own frequencies and lengths.

use std::collections::HashMap;

/// Term-frequency saturation. The value the literature uses.
const K1: f64 = 1.2;

/// How much length normalisation applies. 0 is none, 1 is full.
const B: f64 = 0.75;

/// BM25+ floor under one occurrence, so length normalisation cannot drive it
/// to the value of an absence. Lv and Zhai, doi:10.1145/2063576.2063584.
const DELTA: f64 = 1.0;

/// Dirichlet prior for query likelihood, in pseudo-tokens. Zhai and Lafferty,
/// doi:10.1145/984321.984322; the paper's value, not fitted here.
const MU: f64 = 2000.0;

/// Okapi parameters for [`saturation`].
///
/// [`Default`] is `k1 = 1.2` and `b = 0.75`, the pair [`Index`] scores with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    k1: f64,
    b: f64,
}

impl Params {
    /// Term-frequency saturation `k1` and length weight `b`.
    ///
    /// The values are not clamped.
    #[must_use]
    pub fn new(k1: f64, b: f64) -> Self {
        Self { k1, b }
    }

    /// Term-frequency saturation.
    #[must_use]
    pub fn k1(self) -> f64 {
        self.k1
    }

    /// How much length normalisation applies. 0 is none, 1 is full.
    #[must_use]
    pub fn b(self) -> f64 {
        self.b
    }

    /// [`length_norm`] at this `b`, tied to this `k1`.
    #[inline]
    pub fn length_norm(self, dl: f64, avgdl: f64) -> LengthNorm {
        LengthNorm {
            k1: self.k1,
            norm: length_factor(self.b, dl, avgdl),
        }
    }

    /// [`saturation`] at this `k1` and `b`.
    #[must_use]
    #[inline]
    pub fn saturation(self, tf: f64, dl: f64, avgdl: f64) -> f64 {
        self.length_norm(dl, avgdl).saturation(tf)
    }
}

impl Default for Params {
    fn default() -> Self {
        Self { k1: K1, b: B }
    }
}

/// `ln(1 + (n - df + 0.5) / (df + 0.5))`.
///
/// The intended arguments are finite, with `0 <= df <= n`. `n` is how
/// many documents the caller has. `df` is how many of them contain the
/// term. `df == 0` stays on this formula, which is what [`Index::idf`]
/// returns for a term it has not seen. A caller that wants that term to
/// add nothing checks `df` first. Input outside that domain, including
/// a `df` above `n`, is evaluated by the same formula and does not panic.
///
/// ```
/// use packset_core::bm25::idf;
///
/// let rare = idf(3.0, 1.0);
/// let common = idf(3.0, 3.0);
/// assert!(rare > common);
/// assert!(common > 0.0);
/// assert_eq!(idf(2.0, 1.0).to_bits(), std::f64::consts::LN_2.to_bits());
/// ```
#[must_use]
#[inline(always)]
pub fn idf(n: f64, df: f64) -> f64 {
    rgsafemath_core::ln1p_certified((n - df + 0.5) / (df + 0.5))
}

/// Length factor `1 - b + b * dl / avgdl` at the default `b`, tied to
/// the default `k1`.
///
/// Hoist this once per field, then call [`LengthNorm::saturation`] for
/// each term. `dl` is the length the caller charges. It need not be the
/// token count of a bag.
///
/// The intended mean is finite and strictly positive. A mean that is not
/// strictly positive yields the factor 1. Otherwise the factor is
/// evaluated by the same formula, and the function does not panic.
#[inline]
pub fn length_norm(dl: f64, avgdl: f64) -> LengthNorm {
    Params::default().length_norm(dl, avgdl)
}

/// `1 - b + b * dl / avgdl`, or 1 when `avgdl` is not strictly positive.
#[inline]
fn length_factor(b: f64, dl: f64, avgdl: f64) -> f64 {
    if avgdl > 0.0 {
        1.0 - b + b * dl / avgdl
    } else {
        1.0
    }
}

/// Length factor from [`length_norm`], tied to the `k1` of that call.
#[derive(Clone, Copy, Debug, PartialEq)]
#[must_use]
pub struct LengthNorm {
    k1: f64,
    norm: f64,
}

impl LengthNorm {
    /// `tf * (k1 + 1) / (tf + k1 * norm)`.
    ///
    /// A zero `tf` with a finite positive denominator is 0. Input is
    /// evaluated by the same formula, and the function does not panic.
    #[must_use]
    #[inline]
    pub fn saturation(self, tf: f64) -> f64 {
        term_quotient(self.k1 + 1.0, tf, self.k1 * self.norm)
    }
}

/// Term-frequency saturation with `k1 = 1.2` and `b = 0.75`.
///
/// `tf * (k1 + 1) / (tf + k1 * (1 - b + b * dl / avgdl))`.
/// [`length_norm`] hoists the factor when several terms share a length.
/// [`Params::saturation`] takes another pair. See [`length_norm`] for a
/// mean that is not strictly positive.
///
/// A plain BM25 index score can differ from `idf` times this term by a
/// few ulps. The posting loops add the length with a multiply-add.
/// Plain BM25 folds the weight in before dividing.
///
/// ```
/// use packset_core::bm25::saturation;
///
/// let short = saturation(2.0, 4.0, 8.0);
/// let long = saturation(2.0, 40.0, 8.0);
/// assert!(short > long);
/// assert_eq!(saturation(0.0, 4.0, 8.0), 0.0);
/// ```
#[must_use]
#[inline]
pub fn saturation(tf: f64, dl: f64, avgdl: f64) -> f64 {
    length_norm(dl, avgdl).saturation(tf)
}

/// `(numer * tf) / (length_term + tf)`.
///
/// [`LengthNorm::saturation`] passes `k1 + 1` and `k1 * norm`.
/// A BM25 posting passes `weight * idf * (k1 + 1)` and the multiply-add
/// length term. A BM25+ posting passes `k1 + 1` and that length term.
#[inline]
fn term_quotient(numer: f64, tf: f64, length_term: f64) -> f64 {
    (numer * tf) / (length_term + tf)
}

/// Which scoring family answers a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scorer {
    /// Okapi BM25, with no floor.
    Bm25,
    /// BM25 with a floor under each occurrence. The default; it leads plain
    /// BM25 at every granularity measured, see the README.
    #[default]
    Bm25Plus,
    /// Query likelihood with a Dirichlet prior.
    Dirichlet,
}

impl Scorer {
    /// The name this scorer is asked for by, on a command line or in an
    /// environment variable.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::Bm25 => "bm25",
            Self::Bm25Plus => "bm25+",
            Self::Dirichlet => "dirichlet",
        }
    }

    /// Read one from a name, or nothing when the name is not a scorer.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "bm25" | "okapi" => Some(Self::Bm25),
            "bm25+" | "bm25plus" => Some(Self::Bm25Plus),
            "dirichlet" | "ql" | "lm" => Some(Self::Dirichlet),
            _ => None,
        }
    }
}

/// Where one term appears: the document, and how often in it.
type Posting = (u32, u32);

/// Postings per block-max upper-bound block (Ding & Suel, SIGIR 2011,
/// doi:10.1145/2009916.2010048).
const BLOCK_SIZE: usize = 64;

/// L1-resident score accumulation window (4096 * 8 = 32 KiB).
const ACC_BLOCK: usize = 4096;

/// One vocabulary term: its posting list, collection frequency, and per-block
/// upper bounds for safe block-max pruning.
#[derive(Debug, Clone, Default)]
struct TermEntry {
    postings: Vec<Posting>,
    occurrences: u64,
    block_max_tf: Vec<u32>,
    block_min_len: Vec<u32>,
}

impl TermEntry {
    fn push_posting(&mut self, ordinal: u32, count: u32, doc_len: u32) {
        let idx = self.postings.len();
        self.postings.push((ordinal, count));
        self.occurrences += u64::from(count);
        let blk = idx / BLOCK_SIZE;
        if blk == self.block_max_tf.len() {
            self.block_max_tf.push(count);
            self.block_min_len.push(doc_len);
        } else {
            if count > self.block_max_tf[blk] {
                self.block_max_tf[blk] = count;
            }
            if doc_len < self.block_min_len[blk] {
                self.block_min_len[blk] = doc_len;
            }
        }
    }

    fn rebuild_blocks_from(&mut self, from_blk: usize, lengths: &[u32]) {
        let num_blocks = self.postings.len().div_ceil(BLOCK_SIZE);
        self.block_max_tf.truncate(from_blk);
        self.block_min_len.truncate(from_blk);
        self.block_max_tf
            .reserve(num_blocks.saturating_sub(from_blk));
        self.block_min_len
            .reserve(num_blocks.saturating_sub(from_blk));
        for blk in from_blk..num_blocks {
            let start = blk * BLOCK_SIZE;
            let end = (start + BLOCK_SIZE).min(self.postings.len());
            let mut max_tf = 0u32;
            let mut min_len = u32::MAX;
            for &(ord, tf) in &self.postings[start..end] {
                if tf > max_tf {
                    max_tf = tf;
                }
                let dlen = lengths.get(ord as usize).copied().unwrap_or(0);
                if dlen < min_len {
                    min_len = dlen;
                }
            }
            self.block_max_tf.push(max_tf);
            self.block_min_len.push(min_len);
        }
    }
}

/// An inverted index over one corpus, with the statistics BM25 needs.
#[derive(Debug, Clone, Default)]
pub struct Index {
    terms: HashMap<String, TermEntry>,
    lengths: Vec<u32>,
    total_length: u64,
}

/// Skip postings whose ordinal is past the length table. A truncated index
/// must end the walk, not panic or spin on an ordinal that never advances.
#[inline]
fn skip_past_corpus(postings: &[Posting], pos: &mut usize, docs: usize) {
    while postings
        .get(*pos)
        .is_some_and(|(doc, _)| (*doc as usize) >= docs)
    {
        *pos += 1;
    }
}

#[inline]
fn doc_len_at(lengths: &[u32], ord: u32) -> Option<u32> {
    lengths.get(ord as usize).copied()
}

/// Term frequencies of one document, in first-seen order, reusing caller buffers.
fn term_counts_into<'a>(
    tokens: &'a [String],
    order: &mut Vec<(&'a str, u32)>,
    at: &mut HashMap<&'a str, usize>,
) {
    order.clear();
    if tokens.len() <= 32 {
        for term in tokens {
            let s = term.as_str();
            if let Some(entry) = order.iter_mut().find(|(k, _)| *k == s) {
                entry.1 += 1;
            } else {
                order.push((s, 1));
            }
        }
        return;
    }
    at.clear();
    for term in tokens {
        let s = term.as_str();
        match at.get(s) {
            Some(&i) => order[i].1 += 1,
            None => {
                at.insert(s, order.len());
                order.push((s, 1));
            }
        }
    }
}

impl Index {
    /// Build over tokenised documents; a document's ordinal is its position.
    #[must_use]
    pub fn build<'a>(documents: impl IntoIterator<Item = &'a [String]>) -> Self {
        let iter = documents.into_iter();
        let (lower, _) = iter.size_hint();
        let mut index = Self {
            terms: HashMap::new(),
            lengths: Vec::with_capacity(lower),
            total_length: 0,
        };
        let mut counts: Vec<(&str, u32)> = Vec::with_capacity(32);
        let mut scratch: HashMap<&str, usize> = HashMap::new();
        for tokens in iter {
            index.push_with_scratch(tokens, &mut counts, &mut scratch);
        }
        index
    }

    fn push_with_scratch<'a>(
        &mut self,
        tokens: &'a [String],
        counts: &mut Vec<(&'a str, u32)>,
        scratch: &mut HashMap<&'a str, usize>,
    ) {
        let ordinal = u32::try_from(self.lengths.len()).unwrap_or(u32::MAX);
        let doc_len = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
        self.lengths.push(doc_len);
        self.total_length += tokens.len() as u64;
        term_counts_into(tokens, counts, scratch);
        for &(term, count) in counts.iter() {
            if let Some(entry) = self.terms.get_mut(term) {
                entry.push_posting(ordinal, count, doc_len);
            } else {
                let mut entry = TermEntry::default();
                entry.push_posting(ordinal, count, doc_len);
                self.terms.insert(term.to_string(), entry);
            }
        }
    }

    /// Index one more document; its ordinal is the next position. A write
    /// that appends to a corpus extends the index rather than rebuilding it.
    pub fn push(&mut self, tokens: &[String]) {
        let mut counts = Vec::with_capacity(tokens.len().min(32));
        let mut scratch = HashMap::new();
        self.push_with_scratch(tokens, &mut counts, &mut scratch);
    }

    /// Re-index one document in place: the postings `old` gave it are taken
    /// out and `new` is indexed under the same ordinal. A rewritten record
    /// keeps its position in the corpus, so the rest of the index stands.
    pub fn replace(&mut self, ordinal: usize, old: &[String], new: &[String]) {
        let Ok(at) = u32::try_from(ordinal) else {
            return;
        };
        if ordinal >= self.lengths.len() {
            return;
        }
        let mut counts = Vec::new();
        let mut scratch = HashMap::new();
        term_counts_into(old, &mut counts, &mut scratch);
        for &(term, count) in &counts {
            let mut remove_term = false;
            if let Some(entry) = self.terms.get_mut(term) {
                if let Ok(slot) = entry.postings.binary_search_by_key(&at, |(o, _)| *o) {
                    entry.postings.remove(slot);
                    entry.rebuild_blocks_from(slot / BLOCK_SIZE, &self.lengths);
                }
                entry.occurrences = entry.occurrences.saturating_sub(u64::from(count));
                if entry.postings.is_empty() {
                    remove_term = true;
                }
            }
            if remove_term {
                self.terms.remove(term);
            }
        }
        self.total_length = self
            .total_length
            .saturating_sub(u64::from(self.lengths[ordinal]));
        let new_len = u32::try_from(new.len()).unwrap_or(u32::MAX);
        self.lengths[ordinal] = new_len;
        self.total_length += new.len() as u64;
        term_counts_into(new, &mut counts, &mut scratch);
        for &(term, count) in &counts {
            if let Some(entry) = self.terms.get_mut(term) {
                let slot = entry.postings.partition_point(|(o, _)| *o < at);
                entry.postings.insert(slot, (at, count));
                entry.occurrences += u64::from(count);
                entry.rebuild_blocks_from(slot / BLOCK_SIZE, &self.lengths);
            } else {
                let mut entry = TermEntry::default();
                entry.push_posting(at, count, new_len);
                self.terms.insert(term.to_string(), entry);
            }
        }
    }

    /// How many documents are indexed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lengths.len()
    }

    /// Whether anything was indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lengths.is_empty()
    }

    /// Bytes the postings and the occurrence map occupy. The token lists
    /// they were built from are not included; the caller holds those.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        let terms: usize = self
            .terms
            .iter()
            .map(|(term, entry)| {
                term.len()
                    .saturating_add(64)
                    .saturating_add(entry.postings.len() * 8)
                    .saturating_add(entry.block_max_tf.len() * 4)
                    .saturating_add(entry.block_min_len.len() * 4)
            })
            .sum();
        terms
            .saturating_add(self.lengths.len() * 4)
            .saturating_add(64)
    }

    /// How often a term occurs across the corpus, counting repeats.
    #[must_use]
    pub fn occurrences_of(&self, term: &str) -> u64 {
        self.terms.get(term).map_or(0, |e| e.occurrences)
    }

    /// Mean document length in tokens.
    #[must_use]
    pub fn average_length(&self) -> f64 {
        if self.lengths.is_empty() {
            0.0
        } else {
            self.total_length as f64 / self.lengths.len() as f64
        }
    }

    /// Inverse document frequency of `term` in this index.
    ///
    /// A missing term uses `df == 0` on [`idf`].
    #[must_use]
    pub fn idf(&self, term: &str) -> f64 {
        let n = self.lengths.len() as f64;
        let df = self.terms.get(term).map_or(0, |e| e.postings.len()) as f64;
        idf(n, df)
    }

    /// How likely the corpus was to say a term, over all its occurrences.
    fn background(&self, term: &str) -> f64 {
        if self.total_length == 0 {
            return 0.0;
        }
        self.occurrences_of(term) as f64 / self.total_length as f64
    }

    /// Precomputed per-query constants for length normalization: `K1 * norm(d) = c1 * len(d) + c0`.
    #[inline]
    fn k1_norm_coeffs(&self) -> (f64, f64) {
        // Callers fuse with `c1.mul_add(dl, c0)`, not the textbook product.
        let avg = self.average_length();
        if avg > 0.0 {
            (K1 * (1.0 - B), K1 * B / avg)
        } else {
            (K1, 0.0)
        }
    }

    /// Every document carrying a query term, with its score, ordinals ascending.
    #[must_use]
    pub fn score(&self, query: &[String]) -> Vec<(usize, f64)> {
        let weighted: Vec<(String, f64)> = query.iter().map(|t| (t.clone(), 1.0)).collect();
        self.score_weighted_by(Scorer::Bm25, &weighted)
    }

    /// Score against a weighted query; the unweighted form has every weight one.
    #[must_use]
    pub fn score_weighted(&self, query: &[(String, f64)]) -> Vec<(usize, f64)> {
        self.score_weighted_by(Scorer::default(), query)
    }

    /// Score a weighted query in the family the caller named. The index is the
    /// same for all three; the formula is chosen per query.
    #[must_use]
    pub fn score_weighted_by(&self, scorer: Scorer, query: &[(String, f64)]) -> Vec<(usize, f64)> {
        let mut out = Vec::new();
        self.score_weighted_by_each(scorer, query, |ord, score| out.push((ord, score)));
        out
    }

    /// Visit every document carrying a query term in ascending ordinal order
    /// using an L1-resident chunked accumulator (zero hash table, zero sort).
    pub fn score_weighted_by_each(
        &self,
        scorer: Scorer,
        query: &[(String, f64)],
        mut visit: impl FnMut(usize, f64),
    ) {
        if query.is_empty() || self.lengths.is_empty() {
            return;
        }
        let n = self.lengths.len() as f64;
        let total_len = self.total_length as f64;
        let (c0, c1) = self.k1_norm_coeffs();

        // Merge duplicate query terms so each posting list is traversed once.
        let mut active: Vec<(&str, &TermEntry, f64, f64)> = Vec::with_capacity(query.len());
        for (term, weight) in query {
            if !weight.is_finite() || *weight <= 0.0 {
                continue;
            }
            if let Some(existing) = active.iter_mut().find(|(t, _, _, _)| *t == term.as_str()) {
                existing.2 += *weight;
                continue;
            }
            let Some(entry) = self.terms.get(term.as_str()) else {
                continue;
            };
            if entry.postings.is_empty() {
                continue;
            }
            let param = match scorer {
                Scorer::Bm25 | Scorer::Bm25Plus => {
                    let df = entry.postings.len() as f64;
                    idf(n, df)
                }
                Scorer::Dirichlet => {
                    if total_len <= 0.0 || entry.occurrences == 0 {
                        continue;
                    }
                    // Precompute 1 / (MU * background) = total_len / (MU * occurrences).
                    total_len / (MU * entry.occurrences as f64)
                }
            };
            active.push((term.as_str(), entry, *weight, param));
        }

        if active.is_empty() {
            return;
        }

        let lengths = self.lengths.as_slice();
        // Fast path: single active query term needs no accumulator at all.
        if active.len() == 1 {
            let (_, entry, weight, param) = active[0];
            match scorer {
                Scorer::Bm25 => {
                    let scale = weight * param * (K1 + 1.0);
                    for &(ord, tf) in &entry.postings {
                        let Some(doc_len) = doc_len_at(lengths, ord) else {
                            continue;
                        };
                        let c = f64::from(tf);
                        let len = f64::from(doc_len);
                        let score = term_quotient(scale, c, c1.mul_add(len, c0));
                        if score.is_finite() {
                            visit(ord as usize, score);
                        }
                    }
                }
                Scorer::Bm25Plus => {
                    let w_idf = weight * param;
                    for &(ord, tf) in &entry.postings {
                        let Some(doc_len) = doc_len_at(lengths, ord) else {
                            continue;
                        };
                        let c = f64::from(tf);
                        let len = f64::from(doc_len);
                        let score =
                            w_idf * (term_quotient(K1 + 1.0, c, c1.mul_add(len, c0)) + DELTA);
                        if score.is_finite() {
                            visit(ord as usize, score);
                        }
                    }
                }
                Scorer::Dirichlet => {
                    for &(ord, tf) in &entry.postings {
                        let Some(doc_len) = doc_len_at(lengths, ord) else {
                            continue;
                        };
                        let c = f64::from(tf);
                        let len = f64::from(doc_len);
                        let score = weight
                            * (rgsafemath_core::ln1p_certified(c * param)
                                + rgsafemath_core::ln_certified(MU / (len + MU)));
                        if score.is_finite() {
                            visit(ord as usize, score);
                        }
                    }
                }
            }
            return;
        }

        let mut cursors = vec![0usize; active.len()];
        let mut acc = [0.0_f64; ACC_BLOCK];
        let mut mask = [0_u64; ACC_BLOCK / 64];

        loop {
            let docs = lengths.len();
            for (t, &(_, entry, _, _)) in active.iter().enumerate() {
                skip_past_corpus(entry.postings.as_slice(), &mut cursors[t], docs);
            }
            let mut next_doc = u32::MAX;
            for (t, &(_, entry, _, _)) in active.iter().enumerate() {
                if let Some(&(doc, _)) = entry.postings.get(cursors[t]) {
                    if doc < next_doc {
                        next_doc = doc;
                    }
                }
            }
            if next_doc == u32::MAX {
                break;
            }
            let base = (next_doc as usize) & !(ACC_BLOCK - 1);
            let end = (base + ACC_BLOCK).min(lengths.len()) as u32;

            match scorer {
                Scorer::Bm25 => {
                    for (t, &(_, entry, weight, idf)) in active.iter().enumerate() {
                        let scale = weight * idf * (K1 + 1.0);
                        let postings = entry.postings.as_slice();
                        let mut pos = cursors[t];
                        while pos < postings.len() {
                            let (ord, tf) = postings[pos];
                            if ord >= end {
                                break;
                            }
                            let local = ord as usize - base;
                            let c = f64::from(tf);
                            let len = f64::from(lengths[ord as usize]);
                            acc[local] += term_quotient(scale, c, c1.mul_add(len, c0));
                            mask[local >> 6] |= 1_u64 << (local & 63);
                            pos += 1;
                        }
                        cursors[t] = pos;
                    }
                }
                Scorer::Bm25Plus => {
                    for (t, &(_, entry, weight, idf)) in active.iter().enumerate() {
                        let w_idf = weight * idf;
                        let postings = entry.postings.as_slice();
                        let mut pos = cursors[t];
                        while pos < postings.len() {
                            let (ord, tf) = postings[pos];
                            if ord >= end {
                                break;
                            }
                            let local = ord as usize - base;
                            let c = f64::from(tf);
                            let len = f64::from(lengths[ord as usize]);
                            acc[local] +=
                                w_idf * (term_quotient(K1 + 1.0, c, c1.mul_add(len, c0)) + DELTA);
                            mask[local >> 6] |= 1_u64 << (local & 63);
                            pos += 1;
                        }
                        cursors[t] = pos;
                    }
                }
                Scorer::Dirichlet => {
                    for (t, &(_, entry, weight, inv_mu_bg)) in active.iter().enumerate() {
                        let postings = entry.postings.as_slice();
                        let mut pos = cursors[t];
                        while pos < postings.len() {
                            let (ord, tf) = postings[pos];
                            if ord >= end {
                                break;
                            }
                            let local = ord as usize - base;
                            let c = f64::from(tf);
                            let len = f64::from(lengths[ord as usize]);
                            acc[local] += weight
                                * (rgsafemath_core::ln1p_certified(c * inv_mu_bg)
                                    + rgsafemath_core::ln_certified(MU / (len + MU)));
                            mask[local >> 6] |= 1_u64 << (local & 63);
                            pos += 1;
                        }
                        cursors[t] = pos;
                    }
                }
            }

            for (w_idx, bits) in mask.iter_mut().enumerate() {
                let mut w = *bits;
                if w == 0 {
                    continue;
                }
                *bits = 0;
                let word_base = base + (w_idx << 6);
                let local_base = w_idx << 6;
                while w != 0 {
                    let tz = w.trailing_zeros() as usize;
                    w &= w - 1;
                    let local = local_base + tz;
                    let score = acc[local];
                    acc[local] = 0.0;
                    if score.is_finite() {
                        visit(word_base + tz, score);
                    }
                }
            }
        }
    }

    /// Safe exact top-`k` pruning using Block-Max WAND over 64-posting blocks
    /// (Ding & Suel, SIGIR 2011, doi:10.1145/2009916.2010048).
    ///
    /// `max_extra` is a sound upper bound on any additive boost the caller adds
    /// to `relevance` (0.0 for pure lexical top-k). `visit(ordinal, relevance)`
    /// processes the candidate (updating the caller's top-k structure) and
    /// returns the current score threshold (or `f64::NEG_INFINITY` until the
    /// top-k buffer is full). Any document whose exact total score could equal
    /// or exceed the threshold is guaranteed to be visited.
    pub fn score_top_k_weighted_by(
        &self,
        scorer: Scorer,
        query: &[(String, f64)],
        max_extra: f64,
        mut visit: impl FnMut(usize, f64) -> f64,
    ) {
        if query.is_empty() || self.lengths.is_empty() {
            return;
        }
        let n = self.lengths.len() as f64;
        let total_len = self.total_length as f64;
        let (c0, c1) = self.k1_norm_coeffs();
        let lengths = self.lengths.as_slice();

        #[inline]
        fn score_one(
            scorer: Scorer,
            weight: f64,
            param: f64,
            tf: u32,
            doc_len: u32,
            c0: f64,
            c1: f64,
        ) -> f64 {
            let c = f64::from(tf);
            let len = f64::from(doc_len);
            match scorer {
                Scorer::Bm25 => term_quotient(weight * param * (K1 + 1.0), c, c1.mul_add(len, c0)),
                Scorer::Bm25Plus => {
                    weight * param * (term_quotient(K1 + 1.0, c, c1.mul_add(len, c0)) + DELTA)
                }
                Scorer::Dirichlet => {
                    weight
                        * (rgsafemath_core::ln1p_certified(c * param)
                            + rgsafemath_core::ln_certified(MU / (len + MU)))
                }
            }
        }

        struct Cursor<'a> {
            entry: &'a TermEntry,
            weight: f64,
            param: f64,
            pos: usize,
            doc: u32,
            term_ub: f64,
        }

        impl Cursor<'_> {
            #[inline]
            fn block_last_doc(&self, blk: usize) -> u32 {
                let end = ((blk + 1) * BLOCK_SIZE).min(self.entry.postings.len());
                self.entry.postings[end - 1].0
            }

            #[inline]
            fn block_ub(&self, scorer: Scorer, c0: f64, c1: f64, blk: usize) -> f64 {
                score_one(
                    scorer,
                    self.weight,
                    self.param,
                    self.entry.block_max_tf[blk],
                    self.entry.block_min_len[blk],
                    c0,
                    c1,
                )
                .max(0.0)
            }

            /// Return the block covering `target` (first block whose last doc >= target),
            /// or `None` if all postings are strictly below `target`.
            fn block_for(&self, target: u32) -> Option<(usize, u32)> {
                let num_blocks = self.entry.block_max_tf.len();
                let mut blk = self.pos / BLOCK_SIZE;
                if blk >= num_blocks {
                    return None;
                }
                let end_doc = self.block_last_doc(blk);
                if end_doc >= target {
                    return Some((blk, end_doc));
                }
                // Gallop across blocks to locate the block covering `target`.
                let mut step = 1usize;
                while blk + step < num_blocks && self.block_last_doc(blk + step) < target {
                    blk += step;
                    step <<= 1;
                }
                let mut lo = blk + 1;
                let mut hi = (blk + step + 1).min(num_blocks);
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if self.block_last_doc(mid) < target {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                (lo < num_blocks).then(|| (lo, self.block_last_doc(lo)))
            }

            fn advance_to(&mut self, target: u32) {
                let postings = self.entry.postings.as_slice();
                if self.pos >= postings.len() || postings[self.pos].0 >= target {
                    return;
                }
                let mut step = 1usize;
                let mut lo = self.pos;
                while lo + step < postings.len() && postings[lo + step].0 < target {
                    lo += step;
                    step <<= 1;
                }
                let hi = (lo + step + 1).min(postings.len());
                self.pos = lo + postings[lo..hi].partition_point(|&(d, _)| d < target);
                self.doc = postings.get(self.pos).map_or(u32::MAX, |&(d, _)| d);
            }
        }

        let mut merged: Vec<(&str, &TermEntry, f64, f64)> = Vec::with_capacity(query.len());
        for (term, weight) in query {
            if !weight.is_finite() || *weight <= 0.0 {
                continue;
            }
            if let Some(existing) = merged.iter_mut().find(|(t, _, _, _)| *t == term.as_str()) {
                existing.2 += *weight;
                continue;
            }
            let Some(entry) = self.terms.get(term.as_str()) else {
                continue;
            };
            if entry.postings.is_empty() {
                continue;
            }
            let param = match scorer {
                Scorer::Bm25 | Scorer::Bm25Plus => {
                    let df = entry.postings.len() as f64;
                    idf(n, df)
                }
                Scorer::Dirichlet => {
                    if total_len <= 0.0 || entry.occurrences == 0 {
                        continue;
                    }
                    total_len / (MU * entry.occurrences as f64)
                }
            };
            merged.push((term.as_str(), entry, *weight, param));
        }
        if merged.is_empty() {
            return;
        }

        let mut cursors: Vec<Cursor<'_>> = merged
            .into_iter()
            .map(|(_, entry, weight, param)| {
                let mut term_ub = 0.0_f64;
                for blk in 0..entry.block_max_tf.len() {
                    let ub = score_one(
                        scorer,
                        weight,
                        param,
                        entry.block_max_tf[blk],
                        entry.block_min_len[blk],
                        c0,
                        c1,
                    );
                    if ub > term_ub {
                        term_ub = ub;
                    }
                }
                Cursor {
                    doc: entry.postings[0].0,
                    entry,
                    weight,
                    param,
                    pos: 0,
                    term_ub,
                }
            })
            .collect();

        let mut threshold = f64::NEG_INFINITY;
        let eps = 1e-12;

        loop {
            let docs = lengths.len();
            for c in &mut cursors {
                if c.doc != u32::MAX && c.doc as usize >= docs {
                    c.pos = c.entry.postings.len();
                    c.doc = u32::MAX;
                }
            }
            cursors.sort_unstable_by_key(|c| c.doc);
            if cursors[0].doc == u32::MAX {
                break;
            }

            // Find WAND pivot using whole-list upper bounds.
            let mut acc_ub = max_extra;
            let mut pivot_idx = None;
            for (i, c) in cursors.iter().enumerate() {
                if c.doc == u32::MAX {
                    break;
                }
                acc_ub += c.term_ub;
                if acc_ub + eps >= threshold {
                    pivot_idx = Some(i);
                    break;
                }
            }
            let Some(mut p) = pivot_idx else {
                break;
            };
            let pivot_doc = cursors[p].doc;
            while p + 1 < cursors.len() && cursors[p + 1].doc == pivot_doc {
                p += 1;
            }

            // Refine upper bound with the exact blocks covering `pivot_doc`.
            let mut block_sum = max_extra;
            let mut min_block_end = u32::MAX;
            for c in &cursors[..=p] {
                if let Some((blk, end_doc)) = c.block_for(pivot_doc) {
                    block_sum += c.block_ub(scorer, c0, c1, blk);
                    if end_doc < min_block_end {
                        min_block_end = end_doc;
                    }
                }
            }
            if block_sum + eps < threshold {
                // Safe block skip: no doc in [pivot_doc, min_block_end] using
                // only terms in 0..=p can reach `threshold`.
                let next_target = if min_block_end == u32::MAX {
                    u32::MAX
                } else {
                    let mut target = min_block_end.saturating_add(1);
                    if p + 1 < cursors.len() && cursors[p + 1].doc < target {
                        target = cursors[p + 1].doc;
                    }
                    target.max(pivot_doc.saturating_add(1))
                };
                if let Some(best_to_move) = (0..=p).max_by(|&a, &b| {
                    cursors[a]
                        .term_ub
                        .total_cmp(&cursors[b].term_ub)
                        .then_with(|| {
                            cursors[a]
                                .entry
                                .postings
                                .len()
                                .cmp(&cursors[b].entry.postings.len())
                        })
                }) {
                    cursors[best_to_move].advance_to(next_target);
                }
                continue;
            }

            if cursors[0].doc == pivot_doc {
                // All cursors in 0..=p sit at pivot_doc: score it exactly.
                // A posting past the length table is advanced and not scored.
                let doc_len = doc_len_at(lengths, pivot_doc);
                let mut rel_acc = rgsafemath_core::ReproAcc::new();
                for c in &mut cursors[..=p] {
                    if let Some(doc_len) = doc_len {
                        let tf = c.entry.postings[c.pos].1;
                        rel_acc.add(score_one(scorer, c.weight, c.param, tf, doc_len, c0, c1));
                    }
                    c.pos += 1;
                    c.doc = c.entry.postings.get(c.pos).map_or(u32::MAX, |&(d, _)| d);
                }
                let rel = rel_acc.finalize();
                if doc_len.is_some() && rel.is_finite() {
                    threshold = visit(pivot_doc as usize, rel);
                }
            } else {
                // Advance cursors below pivot_doc up to pivot_doc.
                for c in &mut cursors[..p] {
                    if c.doc < pivot_doc {
                        c.advance_to(pivot_doc);
                    }
                }
            }
        }
    }

    /// One term's share of [`Self::score_weighted_by`] for `ordinal`.
    ///
    /// The same addend that function sums, so a caller can keep part of it.
    #[must_use]
    pub(crate) fn term_share(
        &self,
        scorer: Scorer,
        ordinal: usize,
        term: &str,
        weight: f64,
    ) -> f64 {
        if weight <= 0.0 {
            return 0.0;
        }
        let Some(entry) = self.terms.get(term) else {
            return 0.0;
        };
        let Ok(at) = u32::try_from(ordinal) else {
            return 0.0;
        };
        let pos = entry.postings.partition_point(|(posted, _)| *posted < at);
        let Some((_, count)) = entry
            .postings
            .get(pos)
            .copied()
            .filter(|(posted, _)| *posted == at)
        else {
            return 0.0;
        };
        let c = f64::from(count);
        let len = f64::from(self.lengths.get(ordinal).copied().unwrap_or(0));
        let (c0, c1) = self.k1_norm_coeffs();
        let raw = match scorer {
            // `idf` multiplies before the division, a different association.
            Scorer::Bm25 => self.idf(term) * (c * (K1 + 1.0)) / (c1.mul_add(len, c0) + c),
            Scorer::Bm25Plus => {
                self.idf(term) * (term_quotient(K1 + 1.0, c, c1.mul_add(len, c0)) + DELTA)
            }
            Scorer::Dirichlet => {
                let background = self.background(term);
                if background <= 0.0 {
                    return 0.0;
                }
                rgsafemath_core::ln1p_certified(c / (MU * background))
                    + rgsafemath_core::ln_certified(MU / (len + MU))
            }
        };
        weight * raw
    }

    /// RM3: the query expanded from its own first pass, with `alpha` of the
    /// weight kept on the original terms. Lavrenko and Croft,
    /// doi:10.1145/383952.383972; Lv and Zhai, doi:10.1145/1645953.1646259.
    #[must_use]
    pub fn expand(
        &self,
        query: &[String],
        feedback: &[(&[String], f64)],
        terms: usize,
        alpha: f64,
    ) -> Vec<(String, f64)> {
        let mut weights: HashMap<String, f64> = HashMap::new();
        // The words asked for, each worth its share of `alpha`.
        if !query.is_empty() {
            let each = alpha / query.len() as f64;
            for term in query {
                *weights.entry(term.clone()).or_insert(0.0) += each;
            }
        }
        let mut mass_acc = rgsafemath_core::ReproAcc::new();
        for &(_, score) in feedback {
            mass_acc.add(score.max(0.0));
        }
        let mass = mass_acc.finalize();
        if mass <= 0.0 || terms == 0 || alpha >= 1.0 {
            let mut out: Vec<(String, f64)> = weights.into_iter().collect();
            out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            return out;
        }
        // P(t | R), summed over the feedback documents by how well each scored.
        let mut model: HashMap<&str, f64> = HashMap::new();
        for (tokens, score) in feedback {
            if tokens.is_empty() || *score <= 0.0 {
                continue;
            }
            let share = score / mass;
            let length = tokens.len() as f64;
            let mut counts: HashMap<&str, u32> = HashMap::new();
            for term in *tokens {
                *counts.entry(term.as_str()).or_insert(0) += 1;
            }
            for (term, count) in counts {
                *model.entry(term).or_insert(0.0) += share * f64::from(count) / length;
            }
        }
        // P(t | R) unweighted: scoring applies idf once already.
        // Only the top `terms` are kept, so the rest of the vocabulary is
        // partitioned off instead of fully sorted.
        let mut ranked: Vec<(&str, f64)> = model.into_iter().collect();
        let by_weight =
            |a: &(&str, f64), b: &(&str, f64)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0));
        if terms > 0 && ranked.len() > terms {
            ranked.select_nth_unstable_by(terms - 1, by_weight);
            ranked.truncate(terms);
        }
        ranked.sort_by(by_weight);
        let mut total_acc = rgsafemath_core::ReproAcc::new();
        for &(_, value) in &ranked {
            total_acc.add(value);
        }
        let total = total_acc.finalize();
        if total > 0.0 {
            for (term, value) in ranked {
                *weights.entry(term.to_string()).or_insert(0.0) += (1.0 - alpha) * value / total;
            }
        }
        let mut out: Vec<(String, f64)> = weights.into_iter().collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Score a document outside the index against this corpus's statistics.
    #[must_use]
    pub fn score_foreign(&self, query: &[String], document: &[String]) -> f64 {
        if document.is_empty() || self.is_empty() {
            return 0.0;
        }
        let average = self.average_length();
        let norm = if average > 0.0 {
            // Mul_add length, a different association from the textbook product.
            B.mul_add(document.len() as f64 / average, 1.0 - B)
        } else {
            1.0
        };
        let mut counts: HashMap<&str, u32> = HashMap::new();
        for term in document {
            *counts.entry(term.as_str()).or_insert(0) += 1;
        }
        let mut score_acc = rgsafemath_core::ReproAcc::new();
        for term in query {
            let count = f64::from(counts.get(term.as_str()).copied().unwrap_or(0));
            if count == 0.0 {
                continue;
            }
            score_acc.add(self.idf(term) * (count * (K1 + 1.0)) / (K1 * norm).mul_add(1.0, count));
        }
        score_acc.finalize()
    }

    /// The same, against a query whose terms carry weights.
    #[must_use]
    pub fn score_foreign_weighted(&self, query: &[(String, f64)], document: &[String]) -> f64 {
        self.score_foreign_weighted_by(Scorer::default(), query, document)
    }

    /// A text outside the corpus, scored in the family the caller named, so a
    /// card ranked beside atoms is scored the way they are.
    #[must_use]
    pub fn score_foreign_weighted_by(
        &self,
        scorer: Scorer,
        query: &[(String, f64)],
        document: &[String],
    ) -> f64 {
        rgsafemath_core::repro_sum(&self.foreign_parts(scorer, query, document))
    }

    /// One addend of [`Self::score_foreign_weighted_by`] per query term, in
    /// order. A card's stem penalty reads these instead of scoring the
    /// paragraph once per stemmed word.
    pub(crate) fn foreign_parts(
        &self,
        scorer: Scorer,
        query: &[(String, f64)],
        document: &[String],
    ) -> Vec<f64> {
        if document.is_empty() || self.is_empty() {
            return Vec::new();
        }
        let average = self.average_length();
        let length = document.len() as f64;
        let norm = if average > 0.0 {
            // Same mul_add length as `score_foreign`.
            B.mul_add(length / average, 1.0 - B)
        } else {
            1.0
        };
        let mut counts: HashMap<&str, u32> = HashMap::new();
        for term in document {
            *counts.entry(term.as_str()).or_insert(0) += 1;
        }
        query
            .iter()
            .map(|(term, weight)| {
                let count = f64::from(counts.get(term.as_str()).copied().unwrap_or(0));
                if count == 0.0 || !weight.is_finite() || *weight <= 0.0 {
                    return 0.0;
                }
                let saturated = (count * (K1 + 1.0)) / (K1 * norm).mul_add(1.0, count);
                let raw = match scorer {
                    Scorer::Bm25 => self.idf(term) * saturated,
                    Scorer::Bm25Plus => self.idf(term) * (saturated + DELTA),
                    Scorer::Dirichlet => {
                        let background = self.background(term);
                        if background <= 0.0 {
                            return 0.0;
                        }
                        rgsafemath_core::ln1p_certified(count / (MU * background))
                            + rgsafemath_core::ln_certified(MU / (length + MU))
                    }
                };
                let share = weight * raw;
                if share.is_finite() {
                    share
                } else {
                    0.0
                }
            })
            .collect()
    }

    /// Shorten the length table without touching postings. Tests use this to
    /// prove a truncated index does not panic or spin.
    #[cfg(test)]
    fn truncate_lengths_for_test(&mut self, n: usize) {
        self.lengths.truncate(n.min(self.lengths.len()));
        self.total_length = self.lengths.iter().map(|len| u64::from(*len)).sum();
    }
}

#[cfg(test)]
mod scorers {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    /// One long document carrying the term among many short ones without it:
    /// BM25 leaves the occurrence worth almost nothing, BM25+ does not.
    #[test]
    fn a_long_document_stops_being_punished_for_its_length() {
        let filler = "alpha beta gamma delta epsilon zeta eta theta ".repeat(400);
        let long = words(&format!("{filler} lease"));
        let mut corpus: Vec<Vec<String>> = vec![long];
        // Enough short documents that the average length is short and the long
        // one is far above it, which is where the normalisation bites.
        for n in 0..200 {
            corpus.push(words(&format!("alpha beta gamma note {n}")));
        }
        let index = Index::build(corpus.iter().map(Vec::as_slice));

        let query = vec![("lease".to_string(), 1.0)];
        let plain = index.score_weighted_by(Scorer::Bm25, &query);
        let floored = index.score_weighted_by(Scorer::Bm25Plus, &query);

        // Only the long document carries the term at all, so both find it.
        assert_eq!(plain.len(), 1);
        assert_eq!(floored.len(), 1);

        let (_, thin) = plain[0];
        let (_, held) = floored[0];
        assert!(held > thin, "the floor took a point away: {held} vs {thin}");
        assert!(
            thin < 0.25 * index.idf("lease"),
            "this corpus does not show the defect: {thin}"
        );
        assert!(
            held > index.idf("lease"),
            "the floor did not restore the occurrence: {held}"
        );
    }

    /// Query likelihood agrees with BM25 on the best document and disagrees on
    /// the numbers, which is the reason to fuse rather than pick.
    #[test]
    fn the_language_model_is_a_different_opinion() {
        let corpus: Vec<Vec<String>> = vec![
            words("lease lease lease renew renew"),
            words("lease renew claim generation fence token holder quiet reclaim node"),
            words("claim generation fence token"),
        ];
        let index = Index::build(corpus.iter().map(Vec::as_slice));
        let query = vec![("lease".to_string(), 1.0), ("renew".to_string(), 1.0)];

        let best = |scored: Vec<(usize, f64)>| -> usize {
            scored
                .into_iter()
                .max_by(|a, b| a.1.partial_cmp(&b.1).expect("finite"))
                .expect("a hit")
                .0
        };
        assert_eq!(best(index.score_weighted_by(Scorer::Bm25, &query)), 0);
        assert_eq!(best(index.score_weighted_by(Scorer::Dirichlet, &query)), 0);

        let by_bm25 = index.score_weighted_by(Scorer::Bm25, &query);
        let by_lm = index.score_weighted_by(Scorer::Dirichlet, &query);
        assert_eq!(by_bm25.len(), by_lm.len());
        assert!(
            by_bm25
                .iter()
                .zip(&by_lm)
                .any(|((_, one), (_, two))| (one - two).abs() > 1e-9),
            "two derivations returned the same numbers"
        );
    }

    /// An unknown scorer name is refused, not defaulted.
    #[test]
    fn a_scorer_is_named_or_refused() {
        for (name, want) in [
            ("bm25", Scorer::Bm25),
            ("BM25+", Scorer::Bm25Plus),
            (" dirichlet ", Scorer::Dirichlet),
            ("ql", Scorer::Dirichlet),
        ] {
            assert_eq!(Scorer::parse(name), Some(want), "{name}");
        }
        assert_eq!(Scorer::parse("tf-idf"), None);
        assert_eq!(Scorer::parse(""), None);
        for scorer in [Scorer::Bm25, Scorer::Bm25Plus, Scorer::Dirichlet] {
            assert_eq!(Scorer::parse(scorer.token()), Some(scorer));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Vec<String> {
        crate::search::tokens(text)
    }

    fn corpus(texts: &[&str]) -> Index {
        let docs: Vec<Vec<String>> = texts.iter().map(|t| doc(t)).collect();
        Index::build(docs.iter().map(Vec::as_slice))
    }

    fn best(index: &Index, query: &str) -> usize {
        index
            .score(&doc(query))
            .into_iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
            .expect("a hit")
            .0
    }

    /// The whole reason to run this beside the pack's own scorer.
    #[test]
    fn a_rare_word_says_more_than_a_common_one() {
        let index = corpus(&[
            "the parser reads a header",
            "the parser reads a manifest",
            "the parser reads a record",
            "the ripgrep overlay reads a header",
        ]);
        assert!(index.idf("ripgrep") > index.idf("parser"));
        // The atom carrying the rare word wins even though the other three
        // carry a word the query also names.
        assert_eq!(best(&index, "ripgrep parser"), 3);
    }

    /// A term in every document narrows nothing, and must not go negative.
    #[test]
    fn a_word_everything_carries_never_scores_below_nothing() {
        let index = corpus(&["parser one", "parser two", "parser three"]);
        assert!(index.idf("parser") > 0.0);
        let scored = index.score(&doc("parser"));
        assert_eq!(scored.len(), 3);
        assert!(scored.iter().all(|(_, score)| *score > 0.0), "{scored:?}");
    }

    /// Length normalisation: padding an atom must not raise its score.
    #[test]
    fn a_longer_atom_does_not_win_on_length_alone() {
        let padding = "header manifest record token commit branch index atom workspace daemon";
        let index = corpus(&["the parser reads", &format!("the parser reads {padding}")]);
        let scored = index.score(&doc("parser"));
        assert_eq!(scored.len(), 2);
        assert!(scored[0].1 > scored[1].1, "padding raised the score");
    }

    /// Saturation: the second occurrence is worth less than the first.
    #[test]
    fn repeating_a_word_pays_less_each_time() {
        let index = corpus(&["parser", "parser parser", "parser parser parser"]);
        let scored = index.score(&doc("parser"));
        let (once, twice, thrice) = (scored[0].1, scored[1].1, scored[2].1);
        assert!(twice > once);
        assert!(thrice - twice < twice - once);
    }

    /// The point of the postings: a document with no query term is never
    /// touched, let alone returned.
    #[test]
    fn a_document_carrying_no_query_term_is_not_in_the_answer() {
        let index = corpus(&["the parser reads a header", "the overlay writes a record"]);
        assert_eq!(
            index.score(&doc("parser")),
            vec![(0, index.score(&doc("parser"))[0].1)]
        );
        assert!(index.score(&doc("kubernetes")).is_empty());
    }

    #[test]
    fn an_empty_corpus_scores_nothing_rather_than_dividing_by_it() {
        let index = Index::build(std::iter::empty());
        assert!(index.is_empty());
        assert!(index.score(&doc("parser")).is_empty());
        assert_eq!(index.score_foreign(&doc("parser"), &doc("parser")), 0.0);
    }

    /// The point of the expansion: a word the asker did not say, taken from
    /// what the first pass returned, reaches a document the question misses.
    #[test]
    fn an_expansion_reaches_what_the_question_did_not_say() {
        let index = corpus(&[
            "the parser reads a ripgrep header",
            "the ripgrep overlay writes a header",
            "the kubernetes operator reconciles a deployment",
        ]);
        let documents: Vec<Vec<String>> = [
            "the parser reads a ripgrep header",
            "the ripgrep overlay writes a header",
            "the kubernetes operator reconciles a deployment",
        ]
        .iter()
        .map(|text| doc(text))
        .collect();
        let query = doc("parser");
        let first = index.score(&query);
        // Only the atom carrying the word survives the first pass.
        assert_eq!(first.len(), 1);
        let feedback: Vec<(&[String], f64)> = first
            .iter()
            .map(|(ordinal, score)| (documents[*ordinal].as_slice(), *score))
            .collect();
        let expanded = index.expand(&query, &feedback, 10, 0.5);
        assert!(
            expanded.iter().any(|(term, _)| term == "ripgrep"),
            "{expanded:?}"
        );
        let second = index.score_weighted(&expanded);
        // The overlay shares no word with the question and is reached anyway.
        assert!(
            second.iter().any(|(ordinal, _)| *ordinal == 1),
            "{second:?}"
        );
        // And the unrelated atom still is not.
        assert!(
            !second.iter().any(|(ordinal, _)| *ordinal == 2),
            "{second:?}"
        );
    }

    /// Feedback taken on trust is how this drifts, so the words asked for keep
    /// their share whatever the first pass returned.
    #[test]
    fn the_words_asked_for_keep_their_share() {
        let index = corpus(&["parser header", "overlay record"]);
        let documents: Vec<Vec<String>> = ["parser header", "overlay record"]
            .iter()
            .map(|text| doc(text))
            .collect();
        let query = doc("parser");
        let feedback: Vec<(&[String], f64)> = vec![(documents[1].as_slice(), 1.0)];
        let expanded = index.expand(&query, &feedback, 10, 0.5);
        let asked: f64 = expanded
            .iter()
            .filter(|(term, _)| term == "parser")
            .map(|(_, weight)| *weight)
            .sum();
        assert!((asked - 0.5).abs() < 1e-9, "{expanded:?}");
        let guessed: f64 = expanded
            .iter()
            .filter(|(term, _)| term != "parser")
            .map(|(_, weight)| *weight)
            .sum();
        assert!((guessed - 0.5).abs() < 1e-9, "{expanded:?}");
    }

    /// With nothing to learn from, the expanded query is the query.
    #[test]
    fn no_feedback_leaves_the_query_alone() {
        let index = corpus(&["parser header", "overlay record"]);
        let query = doc("parser header");
        let expanded = index.expand(&query, &[], 10, 0.5);
        assert_eq!(expanded.len(), 2);
        let plain = index.score(&query);
        let weighted = index.score_weighted(&expanded);
        assert_eq!(plain.len(), weighted.len());
        // Same ordering, since every term was scaled by the same share.
        let best = |scored: &[(usize, f64)]| {
            scored
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(ordinal, _)| *ordinal)
        };
        assert_eq!(best(&plain), best(&weighted));
    }

    /// A card is weighed against the atoms, and the same words score the same
    /// whichever side of the pack they were written on.
    #[test]
    fn a_foreign_document_is_weighed_against_the_indexed_corpus() {
        let index = corpus(&["the parser reads a header", "the parser reads a manifest"]);
        let indexed = index.score(&doc("parser"))[0].1;
        let foreign = index.score_foreign(&doc("parser"), &doc("the parser reads a header"));
        assert!((indexed - foreign).abs() < 1e-9, "{indexed} vs {foreign}");
    }

    /// Block-Max WAND (`score_top_k_weighted_by`) must return the exact same
    /// top-k set and scores as exhaustive scoring across all three scorers,
    /// multiple 64-doc blocks, additive boosts, duplicate query terms, and
    /// mutated indices (`push` / `replace`).
    #[test]
    fn block_max_wand_matches_exhaustive_top_k() {
        const VOCAB: &[&str] = &[
            "lease", "token", "holder", "reclaim", "fence", "graph", "deed", "manifest", "satchel",
            "proof", "window", "scorer", "ballot", "panel", "voter", "tracker", "issue", "blocker",
            "parent", "claim",
        ];
        let mut state = 0x5EED_CAFE_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut docs: Vec<Vec<String>> = (0..1_200)
            .map(|_| {
                let len = 3 + (next() % 18) as usize;
                (0..len)
                    .map(|_| VOCAB[(next() % VOCAB.len() as u64) as usize].to_string())
                    .collect()
            })
            .collect();
        let mut index = Index::build(docs.iter().map(Vec::as_slice));
        // Exercise incremental mutation paths (push + replace) on block bounds.
        let replaced_doc = doc("lease token holder reclaim lease token");
        index.replace(77, &docs[77], &replaced_doc);
        docs[77] = replaced_doc;
        let pushed_doc = doc("lease lease token holder reclaim");
        index.push(&pushed_doc);
        docs.push(pushed_doc);

        let extras: Vec<f64> = (0..docs.len())
            .map(|i| ((i * 37) % 100) as f64 / 100.0)
            .collect();
        let max_extra = 1.0_f64;

        let queries: Vec<Vec<(String, f64)>> = vec![
            vec![
                ("lease".into(), 1.0),
                ("token".into(), 1.0),
                ("holder".into(), 1.0),
                ("reclaim".into(), 1.0),
            ],
            vec![
                ("lease".into(), 0.7),
                ("lease".into(), 0.3),
                ("satchel".into(), 1.5),
            ],
            vec![("manifest".into(), 1.0)],
        ];

        for scorer in [Scorer::Bm25, Scorer::Bm25Plus, Scorer::Dirichlet] {
            for query in &queries {
                let k = 15usize;
                let mut exact: Vec<(usize, f64)> = index
                    .score_weighted_by(scorer, query)
                    .into_iter()
                    .map(|(ord, rel)| (ord, rel + extras[ord]))
                    .collect();
                exact.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                exact.truncate(k);

                let mut top: Vec<(usize, f64)> = Vec::new();
                index.score_top_k_weighted_by(scorer, query, max_extra, |ord, rel| {
                    let score = rel + extras[ord];
                    top.push((ord, score));
                    top.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    top.truncate(k);
                    if top.len() < k {
                        f64::NEG_INFINITY
                    } else {
                        top.last().map_or(f64::NEG_INFINITY, |&(_, s)| s)
                    }
                });

                assert_eq!(top.len(), exact.len(), "scorer={scorer:?} query={query:?}");
                for ((lo, ls), (ro, rs)) in top.iter().zip(exact.iter()) {
                    assert_eq!(lo, ro, "scorer={scorer:?} query={query:?}");
                    assert!(
                        (ls - rs).abs() < 1e-11,
                        "scorer={scorer:?} ord={lo}: {ls} vs {rs}"
                    );
                }
            }
        }
    }

    /// A length table shorter than the postings used to panic on the single
    /// term path and spin on the multi-term path. Both must finish, and every
    /// ordinal they yield has to still be in the table.
    #[test]
    fn a_truncated_length_table_does_not_panic_or_spin() {
        let docs = [
            doc("lease token holder"),
            doc("lease holder"),
            doc("token holder lease lease"),
        ];
        let mut index = Index::build(docs.iter().map(Vec::as_slice));
        index.truncate_lengths_for_test(1);
        let queries = [
            vec![("lease".to_string(), 1.0)],
            vec![("lease".to_string(), 1.0), ("token".to_string(), 1.0)],
            vec![("lease".to_string(), f64::NAN), ("token".to_string(), 1.0)],
        ];
        for scorer in [Scorer::Bm25, Scorer::Bm25Plus, Scorer::Dirichlet] {
            for query in &queries {
                let scored = index.score_weighted_by(scorer, query);
                assert!(
                    scored
                        .iter()
                        .all(|(ord, score)| *ord < 1 && score.is_finite()),
                    "{scorer:?} {scored:?}"
                );
                let mut top = Vec::new();
                index.score_top_k_weighted_by(scorer, query, 0.0, |ord, rel| {
                    top.push((ord, rel));
                    0.0
                });
                assert!(
                    top.iter().all(|(ord, score)| *ord < 1 && score.is_finite()),
                    "{scorer:?} {top:?}"
                );
            }
        }
    }

    /// The feedback model only keeps its top terms. Partitioning must name
    /// the same terms a full sort would.
    #[test]
    fn expansion_keeps_the_heaviest_terms() {
        let mut tokens = Vec::new();
        for n in 0..40 {
            tokens.push(format!("term{n:02}"));
        }
        let docs: Vec<Vec<String>> = (0..8)
            .map(|row| {
                tokens[row..row + 12]
                    .iter()
                    .map(|term| term.repeat(1 + (row % 3)))
                    .collect()
            })
            .collect();
        let index = Index::build(docs.iter().map(Vec::as_slice));
        let query = vec!["term00".to_string()];
        let feedback: Vec<(&[String], f64)> = docs
            .iter()
            .enumerate()
            .map(|(i, doc)| (doc.as_slice(), 1.0 / (i as f64 + 1.0)))
            .collect();
        let expanded = index.expand(&query, &feedback, 5, 0.5);
        assert!(expanded.len() <= 6, "{expanded:?}");
        assert_eq!(expanded[0].0, "term00");
        let weights: Vec<f64> = expanded.iter().map(|(_, w)| *w).collect();
        assert!(weights.windows(2).all(|pair| pair[0] >= pair[1]));
        assert!(weights.iter().all(|w| w.is_finite() && *w > 0.0));
    }
}

#[cfg(test)]
mod free_term {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn ulps(left: f64, right: f64) -> u64 {
        if left.to_bits() == right.to_bits() {
            return 0;
        }
        left.to_bits().abs_diff(right.to_bits())
    }

    /// The free idf matches the index bit for bit. A reconstructed score
    /// uses the written length product, and the index uses a multiply-add,
    /// so the two agree within a few ulps.
    #[test]
    fn a_free_saturation_agrees_with_the_index() {
        let docs = [
            words("lease token holder"),
            words("lease lease token"),
            words("holder reclaim fence graph deed"),
            words("quiet node"),
            words("lease"),
        ];
        let index = Index::build(docs.iter().map(Vec::as_slice));
        let n = index.len() as f64;
        let avg = index.average_length();
        for term in ["lease", "token", "holder", "absent"] {
            let df = docs
                .iter()
                .filter(|doc| doc.iter().any(|word| word == term))
                .count() as f64;
            assert_eq!(index.idf(term).to_bits(), idf(n, df).to_bits(), "{term}");
        }

        let query = vec![("lease".to_string(), 1.0), ("token".to_string(), 0.5)];
        let scored = index.score_weighted_by(Scorer::Bm25Plus, &query);
        for (ord, score) in scored {
            let mut expect = 0.0;
            for (term, weight) in &query {
                let tf = docs[ord].iter().filter(|word| *word == term).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                let df = docs
                    .iter()
                    .filter(|doc| doc.iter().any(|word| word == term))
                    .count() as f64;
                let term_score = saturation(tf, docs[ord].len() as f64, avg);
                expect += weight * idf(n, df) * (term_score + DELTA);
            }
            assert!(
                ulps(score, expect) <= 8,
                "ord {ord}: {score} vs {expect} ({} ulps)",
                ulps(score, expect)
            );
        }

        let plain = index.score_weighted_by(Scorer::Bm25, &query);
        for (ord, score) in plain {
            let mut expect = 0.0;
            for (term, weight) in &query {
                let tf = docs[ord].iter().filter(|word| *word == term).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                let df = docs
                    .iter()
                    .filter(|doc| doc.iter().any(|word| word == term))
                    .count() as f64;
                expect += weight * idf(n, df) * saturation(tf, docs[ord].len() as f64, avg);
            }
            assert!(
                ulps(score, expect) <= 4,
                "ord {ord}: {score} vs {expect} ({} ulps)",
                ulps(score, expect)
            );
        }
    }

    #[test]
    fn known_idf_and_saturation_values() {
        assert_eq!(Params::default().k1(), 1.2);
        assert_eq!(Params::default().b(), 0.75);
        assert_eq!(idf(10.0, 0.0).to_bits(), 22.0_f64.ln().to_bits());
        assert!(idf(3.0, 3.0) > 0.0);
        assert!(idf(10.0, 40.0).is_finite() && idf(10.0, 40.0) < 0.0);
        assert_eq!(saturation(2.0, 4.0, 4.0).to_bits(), 1.375_f64.to_bits());
        assert_eq!(saturation(0.0, 10.0, 8.0), 0.0);
        assert_eq!(
            saturation(2.0, 5.0, 0.0).to_bits(),
            saturation(2.0, 9.0, 9.0).to_bits()
        );
        let custom = Params::new(2.0, 0.0);
        let custom_term = custom.saturation(2.0, 10.0, 8.0);
        assert_eq!(custom_term.to_bits(), 1.5_f64.to_bits());
        assert_ne!(custom_term.to_bits(), saturation(2.0, 10.0, 8.0).to_bits());
        assert_eq!(
            saturation(2.0, 9.0, 5.0).to_bits(),
            Params::default().saturation(2.0, 9.0, 5.0).to_bits()
        );
        assert_eq!(
            length_norm(9.0, 5.0).saturation(2.0).to_bits(),
            saturation(2.0, 9.0, 5.0).to_bits()
        );
    }

    #[test]
    fn a_hoisted_offset_matches_the_full_term() {
        let params = Params::new(1.6, 0.4);
        let fields = [
            (0.0, 1.0),
            (2.0, 4.0),
            (3.5, 8.0),
            (40.0, 12.25),
            (1.0, 0.0),
        ];
        for (dl, avg) in fields {
            for tf in [0.0, 0.5, 1.0, 2.0, 7.0] {
                let k1 = Params::default().k1();
                let b = Params::default().b();
                let norm = if avg > 0.0 {
                    1.0 - b + b * dl / avg
                } else {
                    1.0
                };
                let written = tf * (k1 + 1.0) / (tf + k1 * norm);
                assert_eq!(
                    saturation(tf, dl, avg).to_bits(),
                    written.to_bits(),
                    "written {tf} {dl} {avg}"
                );
                assert_eq!(
                    length_norm(dl, avg).saturation(tf).to_bits(),
                    written.to_bits(),
                    "hoisted {tf} {dl} {avg}"
                );
                let custom_norm = if avg > 0.0 {
                    1.0 - params.b() + params.b() * dl / avg
                } else {
                    1.0
                };
                let custom_written = tf * (params.k1() + 1.0) / (tf + params.k1() * custom_norm);
                assert_eq!(
                    params.saturation(tf, dl, avg).to_bits(),
                    custom_written.to_bits(),
                    "custom {tf} {dl} {avg}"
                );
            }
        }
    }

    #[test]
    fn edges_do_not_panic() {
        assert!(idf(f64::NAN, 1.0).is_nan());
        assert!(idf(1.0, f64::NAN).is_nan());
        assert!(idf(1.0, f64::INFINITY).is_nan());
        assert!(idf(0.0, 0.0).is_finite());
        let k1 = Params::default().k1();
        let b = Params::default().b();
        for mean in [0.0, -3.0, f64::NAN, f64::NEG_INFINITY] {
            assert_eq!(
                saturation(3.0, 4.0, mean).to_bits(),
                saturation(3.0, 9.0, 9.0).to_bits(),
                "{mean}"
            );
        }
        let inf_norm = 1.0 - b + b * 4.0 / f64::INFINITY;
        let inf_expect = 3.0 * (k1 + 1.0) / (3.0 + k1 * inf_norm);
        assert_eq!(
            saturation(3.0, 4.0, f64::INFINITY).to_bits(),
            inf_expect.to_bits()
        );
        assert!(saturation(1.0, f64::NAN, 4.0).is_nan());
        assert_eq!(saturation(0.0, 4.0, 8.0), 0.0);
        assert!(Params::new(0.0, 0.0).saturation(0.0, 4.0, 8.0).is_nan());
        assert!(saturation(f64::INFINITY, 4.0, 8.0).is_nan());
        assert!(saturation(f64::NAN, 4.0, 8.0).is_nan());
        assert!(Params::new(f64::NAN, 0.75)
            .saturation(1.0, 1.0, 1.0)
            .is_nan());
        let empty = Index::build(std::iter::empty());
        assert_eq!(empty.idf("x").to_bits(), idf(0.0, 0.0).to_bits());
    }

    /// A card outside the index uses the same idf. Its length term is a
    /// different association, so the scores agree within a few ulps.
    #[test]
    fn a_foreign_score_agrees_with_the_free_term() {
        let docs = [
            words("the parser reads a header"),
            words("the parser reads a manifest"),
            words("the overlay writes a record"),
        ];
        let index = Index::build(docs.iter().map(Vec::as_slice));
        let query = vec![("parser".to_string(), 1.0), ("header".to_string(), 2.0)];
        let card = words("the parser reads a header");
        let got = index.score_foreign_weighted_by(Scorer::Bm25, &query, &card);
        let n = index.len() as f64;
        let avg = index.average_length();
        let mut expect = 0.0;
        for (term, weight) in &query {
            let tf = card.iter().filter(|word| *word == term).count() as f64;
            if tf == 0.0 {
                continue;
            }
            let df = docs
                .iter()
                .filter(|doc| doc.iter().any(|word| word == term))
                .count() as f64;
            expect += weight * idf(n, df) * saturation(tf, card.len() as f64, avg);
        }
        assert!(
            ulps(got, expect) <= 8,
            "{got} vs {expect} ({} ulps)",
            ulps(got, expect)
        );
    }
}
