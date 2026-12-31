//! Scoring over a pack: the prefix-and-edit scan, BM25 over the index, the
//! learned ballots, and the fuse that merges them.

use std::borrow::Borrow;

use serde_json::{json, Map, Value};

use crate::{clock, record};

/// A query token shorter than this matches exactly or not at all.
pub const SHORT_EXACT: usize = 4;
/// The most a proper prefix can score before coverage scales it down.
/// Exact is 4. This cap plus a full point of recency stays under that,
/// so a fresh prefix cannot tie an exact word that has aged out.
const PREFIX_CAP: f64 = 2.5;
/// Days over which a hit's recency weight halves.
pub const RECENCY_HALF_LIFE_DAYS: f64 = 14.0;

/// How `/v1/search` chooses its top k.
///
/// [`Rank::Fused`] is the shipped order: a lexical ballot adds the
/// fourteen-day half-life, and the fuse then scales by retrievability.
/// [`Rank::Relevance`] keeps the lexical, BM25 and cosine scores and
/// leaves that decay off, so an older lesson that scores above a fresher
/// lookalike is not cut for it. Age leaves the score, not the tie: at an
/// equal score the newer write still leads, as in every mode ([`Tie`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rank {
    /// Recency on the lexical ballots, then the panel's retrievability.
    #[default]
    Fused,
    /// Lexical, BM25 and cosine. No recency and no retrievability.
    Relevance,
}

impl Rank {
    /// A missing or empty value is the shipped order. `fused` names it.
    /// `relevance` drops age. Anything else is a typo and is refused,
    /// rather than silently searching the default.
    pub fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Fused),
            Some(name) => match name.to_ascii_lowercase().as_str() {
                "fused" => Ok(Self::Fused),
                "relevance" => Ok(Self::Relevance),
                _ => Err("rank must be fused or relevance"),
            },
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fused => "fused",
            Self::Relevance => "relevance",
        }
    }
}

/// The half-life added to a lexical ballot. Relevance mode adds none:
/// one day of age is enough to put a fresh lookalike ahead of the
/// lesson that shares its words, and the cut at k then drops the lesson.
#[inline]
fn age_weight_ms(ts: Option<&str>, now_ms: Option<i64>, rank: Rank) -> f64 {
    match rank {
        Rank::Relevance => 0.0,
        Rank::Fused => recency_ms(ts, now_ms),
    }
}

/// Words carrying no signal, dropped from a query and from the text.
/// Kept sorted for O(log N) lookup.
pub const STOP: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "being", "but", "by", "can", "could", "do",
    "does", "for", "from", "if", "in", "is", "it", "its", "me", "my", "no", "not", "of", "on",
    "or", "our", "please", "should", "than", "that", "the", "then", "these", "this", "those", "to",
    "was", "we", "were", "what", "when", "where", "which", "who", "will", "with", "would", "yes",
    "you", "your",
];

#[inline]
fn is_stopword(token: &str) -> bool {
    // Longest stopword in STOP is 6 bytes ("please", "should").
    token.len() <= 6 && STOP.binary_search(&token).is_ok()
}

/// One atom.
pub type Record = Map<String, Value>;

/// Whether the lexical path folds a word to its stem. On by default;
/// `PACKSET_STEM=off` turns it off. Measured in the README's retrieval table.
#[must_use]
fn stemming() -> bool {
    // Read once. A search tokenises every surviving atom, and `env::var`
    // takes the environment lock on each call.
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        let Ok(val) = std::env::var("PACKSET_STEM") else {
            return true;
        };
        let trimmed = val.trim();
        !(trimmed.eq_ignore_ascii_case("off")
            || trimmed == "0"
            || trimmed.eq_ignore_ascii_case("no")
            || trimmed.eq_ignore_ascii_case("false"))
    })
}

/// The stemmer, built once. Snowball's English, which is Porter's suffix
/// stripping as its author later revised it (doi:10.1108/eb046814).
fn stemmer() -> &'static rust_stemmers::Stemmer {
    static ENGLISH: std::sync::OnceLock<rust_stemmers::Stemmer> = std::sync::OnceLock::new();
    ENGLISH.get_or_init(|| rust_stemmers::Stemmer::create(rust_stemmers::Algorithm::English))
}

/// `_`, `-`, `.` and `/` stay inside an identifier and also divide it.
fn is_connector(byte: u8) -> bool {
    matches!(byte, b'_' | b'-' | b'.' | b'/')
}

#[inline]
fn fold_with(token: &str, do_stem: bool) -> String {
    if !do_stem || token.bytes().any(|b| b.is_ascii_digit() || is_connector(b)) {
        return token.to_string();
    }
    stemmer().stem(token).into_owned()
}

/// Fold one token to its stem. Applied to both index and query, or neither.
#[must_use]
pub fn fold(token: &str) -> String {
    fold_with(token, stemming())
}

/// A camelCase or letter/digit boundary falls just before `index`.
fn splits_before(bytes: &[u8], index: usize) -> bool {
    let prev = bytes[index - 1];
    let cur = bytes[index];
    if is_connector(prev) || is_connector(cur) {
        return false;
    }
    let prev_letter = prev.is_ascii_alphabetic();
    let cur_letter = cur.is_ascii_alphabetic();
    if (prev_letter && cur.is_ascii_digit()) || (prev.is_ascii_digit() && cur_letter) {
        return true;
    }
    if prev.is_ascii_lowercase() && cur.is_ascii_uppercase() {
        return true;
    }
    // `HTTPResponse` splits before the last capital of the run. A single
    // lower letter before a digit, as in `IPv6`, stays with the run.
    if prev.is_ascii_uppercase() && cur.is_ascii_uppercase() {
        let Some(&next) = bytes.get(index + 1) else {
            return false;
        };
        if !next.is_ascii_lowercase() {
            return false;
        }
        let mut end = index + 1;
        while end < bytes.len() && bytes[end].is_ascii_lowercase() {
            end += 1;
        }
        return end - (index + 1) > 1 || bytes.get(end).is_some_and(u8::is_ascii_alphabetic);
    }
    false
}

/// The pieces of one identifier. Connectors are the boundaries, not pieces.
fn identifier_parts(span: &str) -> Vec<&str> {
    let bytes = span.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut index = 1usize;
    while index < bytes.len() {
        if is_connector(bytes[index]) {
            if start < index {
                parts.push(&span[start..index]);
            }
            index += 1;
            while index < bytes.len() && is_connector(bytes[index]) {
                index += 1;
            }
            start = index;
            continue;
        }
        if splits_before(bytes, index) {
            parts.push(&span[start..index]);
            start = index;
        }
        index += 1;
    }
    if start < bytes.len() {
        parts.push(&span[start..]);
    }
    parts
}

/// Each maximal identifier in `text`, with connectors trimmed off the ends.
fn for_each_span(text: &str, mut each: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index].is_ascii_alphanumeric() || is_connector(bytes[index]) {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || is_connector(bytes[index]))
            {
                index += 1;
            }
            let mut from = start;
            let mut to = index;
            while from < to && is_connector(bytes[from]) {
                from += 1;
            }
            while to > from && is_connector(bytes[to - 1]) {
                to -= 1;
            }
            if from < to {
                each(&text[from..to]);
            }
        } else {
            index += 1;
        }
    }
}

/// One indexed word: the spelling, and the stem the postings store.
struct Piece {
    surface: String,
    folded: String,
}

/// The words [`tokens`] returns, with the spelling kept beside the stem.
///
/// The index and the query are both built from [`Piece::folded`], so one
/// form of a word finds the other. [`Piece::surface`] is what was written,
/// and search uses it to keep that spelling above a stem-only hit.
fn pieces(text: &str) -> Vec<Piece> {
    let do_stem = stemming();
    let mut out = Vec::new();
    for_each_span(text, |span| {
        let parts = identifier_parts(span);
        if parts.len() > 1 {
            let joined = span.to_ascii_lowercase();
            // The joined form is a name, so it is not stemmed.
            if !is_stopword(&joined) {
                out.push(Piece {
                    folded: joined.clone(),
                    surface: joined,
                });
            }
        }
        for part in parts {
            let lower = part.to_ascii_lowercase();
            // Stopwords are dropped before folding. The list is the words
            // as written, and a stemmer would not leave them matching it.
            if !is_stopword(&lower) {
                out.push(Piece {
                    folded: fold_with(&lower, do_stem),
                    surface: lower,
                });
            }
        }
    });
    out
}

/// Lowercase tokens with the stopwords dropped.
///
/// An identifier is kept whole and also split on `_`, `-`, `.`, `/`, a
/// letter/digit edge and a camelCase boundary. `list_scans` and `list scans`
/// share `list` and the stem of `scans`, and `SHA-1` shares its pieces with
/// `sha1`. The joined form is the name as written, so a query that spells
/// the identifier still matches it exactly. The lexical index is built from
/// these tokens when a pack is searched. The atoms on disk are unchanged,
/// so an existing pack needs no rebuild.
#[must_use]
pub fn tokens(text: &str) -> Vec<String> {
    pieces(text).into_iter().map(|piece| piece.folded).collect()
}

/// Paragraphs, or lines when the text is one block.
///
/// A card written as a list of one-line claims would otherwise score as a
/// single paragraph and return the whole file as one hit.
#[must_use]
pub fn paragraphs(text: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                let joined = current.join("\n").trim().to_string();
                if !joined.is_empty() {
                    parts.push(joined);
                }
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        let joined = current.join("\n").trim().to_string();
        if !joined.is_empty() {
            parts.push(joined);
        }
    }
    if parts.len() <= 1 {
        parts = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
    }
    parts
}

/// Edit distance, saturating at two.
///
/// Two is as far as the caller ever looks, so counting past it would be work
/// nobody reads.
#[must_use]
pub fn edits(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > 1 {
        return 2;
    }
    if a.len() == b.len() {
        return a.iter().zip(b).filter(|(x, y)| x != y).count();
    }
    let (short, long) = if a.len() > b.len() { (b, a) } else { (a, b) };
    let (mut i, mut j, mut diffs) = (0usize, 0usize, 0usize);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
            continue;
        }
        diffs += 1;
        j += 1;
        if diffs > 1 {
            return diffs;
        }
    }
    diffs + (long.len() - j)
}

/// Fast-path check for `edits(a, b) <= 1` with early exit on the 2nd mismatch.
#[inline]
fn edits_within_one(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() == b.len() {
        let mut diffs = 0usize;
        for (&x, &y) in a.iter().zip(b) {
            if x != y {
                diffs += 1;
                if diffs > 1 {
                    return false;
                }
            }
        }
        return true;
    }
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let (short, long) = if a.len() > b.len() { (b, a) } else { (a, b) };
    let (mut i, mut j, mut diffs) = (0usize, 0usize, 0usize);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
            continue;
        }
        diffs += 1;
        j += 1;
        if diffs > 1 {
            return false;
        }
    }
    diffs + (long.len() - j) <= 1
}

/// How well one query token answers to one text token.
#[must_use]
pub fn token_score(query: &str, hay: &str) -> f64 {
    if query.is_empty() || hay.is_empty() {
        return 0.0;
    }
    if hay == query {
        return 4.0;
    }
    // "pr" is not a prefix of "prefers": a short query would match half the
    // pack on prefix alone, so it has to be exact.
    if query.len() < SHORT_EXACT {
        return 0.0;
    }
    if hay.starts_with(query) {
        // Four letters of a long identifier cover little of it and score
        // far under a word. A near-complete prefix stays under the cap.
        let coverage = query.len() as f64 / hay.len() as f64;
        return PREFIX_CAP * coverage;
    }
    if hay.len() > query.len() && hay.contains(query) {
        return 2.0;
    }
    if edits_within_one(query, hay) {
        return 1.5;
    }
    0.0
}

/// Half-life decay on a timestamp against a pre-parsed `now_ms`.
#[inline]
fn recency_ms(ts: Option<&str>, now_ms: Option<i64>) -> f64 {
    let Some(ts) = ts.filter(|t| !t.is_empty()) else {
        return 1.0;
    };
    let Some(a) = clock::parse_millis(ts) else {
        return 1.0;
    };
    let days = match now_ms {
        Some(b) => ((b - a) as f64 / 86_400_000.0).max(0.0),
        None => 0.0,
    };
    if days == 0.0 {
        return 1.0;
    }
    rgsafemath_core::pow_certified(2.0, -days / RECENCY_HALF_LIFE_DAYS)
}

/// Half-life decay on a timestamp. A missing one counts as current.
#[must_use]
pub fn recency(ts: Option<&str>, now: &str) -> f64 {
    recency_ms(ts, clock::parse_millis(now))
}

/// The best each query token can do against the text, summed.
#[must_use]
pub fn text_score(query_tokens: &[String], text: &str) -> f64 {
    tokens_score(query_tokens, &tokens(text))
}

/// [`text_score`] over a text already tokenised: the best each query token
/// does against any token of the text, summed.
#[must_use]
pub fn tokens_score(query_tokens: &[String], hay: &[String]) -> f64 {
    tokens_score_bounded(query_tokens, hay, 0.0)
}

/// Exact [`tokens_score`] that aborts early as soon as the maximum possible
/// score from the remaining query tokens cannot reach `min_rel`.
#[inline]
fn tokens_score_bounded(query_tokens: &[String], hay: &[String], min_rel: f64) -> f64 {
    if hay.is_empty() {
        return 0.0;
    }
    let q_count = query_tokens.len();
    if min_rel > 0.0 && (q_count as f64) * 4.0 + 1e-12 < min_rel {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    for (i, q) in query_tokens.iter().enumerate() {
        let rem_max = ((q_count - 1 - i) as f64) * 4.0;
        let need = min_rel - sum - rem_max;
        if need > 4.0 + 1e-12 {
            return 0.0;
        }
        let qs = q.as_str();
        if qs.is_empty() {
            if sum + rem_max + 1e-12 < min_rel {
                return 0.0;
            }
            continue;
        }
        let qlen = qs.len();
        if qlen < SHORT_EXACT {
            if hay.iter().any(|h| h.as_str() == qs) {
                sum += 4.0;
            }
            if sum + rem_max + 1e-12 < min_rel {
                return 0.0;
            }
            continue;
        }
        let check_prefix = need <= 3.0 + 1e-12;
        let check_contains = need <= 2.0 + 1e-12;
        let check_edits = need <= 1.5 + 1e-12;
        let mut best = 0.0_f64;
        for h in hay {
            let hs = h.as_str();
            if hs == qs {
                best = 4.0;
                break;
            }
            if check_prefix && best < 3.0 && hs.starts_with(qs) {
                best = 3.0;
                continue;
            }
            if check_contains && best < 2.0 && hs.len() > qlen && hs.contains(qs) {
                best = 2.0;
                continue;
            }
            if check_edits && best < 1.5 && qlen.abs_diff(hs.len()) <= 1 && edits_within_one(qs, hs)
            {
                best = 1.5;
            }
        }
        sum += best;
        if sum + rem_max + 1e-12 < min_rel {
            return 0.0;
        }
    }
    sum
}

/// Share of a term's weight kept when the record carries another form of
/// the word. The spelling that was asked for keeps the whole weight, so
/// it ranks above the stem. A term the record does not carry adds nothing,
/// and the terms it does carry still rank the record.
const STEM_MATCH: f64 = 0.5;

fn spelled_as_asked(piece: &Piece, have: &[Piece]) -> bool {
    have.iter().any(|got| got.surface == piece.surface)
}

fn shares_stem(piece: &Piece, have: &[Piece]) -> bool {
    have.iter().any(|got| got.folded == piece.folded)
}

/// Full weight for the asked spelling, a prefix, or an edit. Half weight
/// when the record has the stem under a different spelling.
fn scale_stem(score: f64, piece: &Piece, have: &[Piece]) -> f64 {
    if score == 0.0 || spelled_as_asked(piece, have) {
        return score;
    }
    if shares_stem(piece, have) {
        return score * STEM_MATCH;
    }
    score
}

/// Exact upper bound on [`lexical_term_score`] computed solely from pre-cached
/// folded tokens, without re-tokenizing `atom` via `atom_pieces`. Because
/// [`scale_stem`] only ever keeps a score or scales it by `STEM_MATCH <= 1.0`,
/// `lexical_term_score <= lexical_upper_bound` always holds.
fn lexical_upper_bound(asked: &[Piece], hay: &[String], min_rel: f64) -> f64 {
    if hay.is_empty() {
        return 0.0;
    }
    let mut total = 0.0f64;
    let mut remaining = asked.len();
    for piece in asked {
        remaining -= 1;
        let mut best = 0.0f64;
        for term in hay {
            let score = token_score(&piece.folded, term);
            if score > best {
                best = score;
                if best >= 4.0 {
                    break;
                }
            }
        }
        total += best;
        if min_rel > 0.0 && total + (remaining as f64) * 4.0 + 1e-12 < min_rel {
            return 0.0;
        }
    }
    total
}

/// [`tokens_score`] with a stem-only hit at [`STEM_MATCH`].
fn best_against(folded: &str, hay: &[String]) -> f64 {
    let mut best = 0.0;
    for term in hay {
        let score = token_score(folded, term);
        if score > best {
            best = score;
            // 4 is an exact token. Nothing later in the document can beat it.
            if best >= 4.0 {
                break;
            }
        }
    }
    best
}

fn lexical_term_score(asked: &[Piece], hay: &[String], have: &[Piece]) -> f64 {
    if hay.is_empty() {
        return 0.0;
    }
    asked
        .iter()
        .map(|piece| scale_stem(best_against(&piece.folded, hay), piece, have))
        .sum()
}

/// The weighted query is the folded words of the question, each at weight one.
/// An expanded query carries other weights and is left as the scorer wrote it.
fn plain_word_query(asked: &[Piece], query: &[(String, f64)]) -> bool {
    asked.len() == query.len()
        && asked
            .iter()
            .zip(query)
            .all(|(piece, (term, weight))| piece.folded == *term && *weight == 1.0)
}

/// Weight to take off a plain query for pieces that matched only by stem.
fn stem_penalty(
    have: &[Piece],
    asked: &[Piece],
    query: &[(String, f64)],
    mut share_of: impl FnMut(&str, f64) -> f64,
) -> f64 {
    let mut penalty = 0.0;
    for (piece, (term, weight)) in asked.iter().zip(query) {
        if spelled_as_asked(piece, have) || !shares_stem(piece, have) {
            continue;
        }
        penalty += (1.0 - STEM_MATCH) * share_of(term, *weight);
    }
    penalty
}

fn trust_of(atom: &Record) -> f64 {
    record::rank_trust(atom, 1.0)
}

fn atom_in_set(atom: &Record, set: Option<&str>) -> bool {
    match set {
        None => true,
        Some(name) => atom.get("set").and_then(Value::as_str) == Some(name),
    }
}

fn file_hits(field: &str, text: &str, asked: &[Piece], bias: f64) -> Vec<Value> {
    paragraphs(text)
        .into_iter()
        .filter_map(|para| {
            let have = pieces(&para);
            let hay: Vec<String> = have.iter().map(|piece| piece.folded.clone()).collect();
            let score = lexical_term_score(asked, &hay, &have);
            (score != 0.0).then(|| {
                // A card is a file the person edits, so its labels are read
                // off the paragraph rather than stored beside it.
                let labels = record::flag_labels(&para);
                let mut hit = json!({
                    "field": field,
                    "id": Value::Null,
                    "kind": field,
                    "text": para,
                    "score": score + bias,
                });
                if !labels.is_empty() {
                    hit[record::LABELS] = json!(labels);
                }
                hit
            })
        })
        .collect()
}

/// The `k` best candidates as (score, ordinal); a hit is built for the
/// survivors only. Order matches `sort_hits`.
struct TopK<'a> {
    k: usize,
    // A min-heap on (score, tie) through `Reverse`, so the root is the weakest
    // survivor and is what a stronger candidate displaces.
    heap: std::collections::BinaryHeap<std::cmp::Reverse<Candidate<'a>>>,
}

/// One scored atom, ordered the way the final list is.
#[derive(Debug, Clone, Copy)]
struct Candidate<'a> {
    score: f64,
    tie: Tie<'a>,
    ordinal: usize,
}

impl PartialEq for Candidate<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for Candidate<'_> {}
impl PartialOrd for Candidate<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Candidate<'_> {
    /// Greater is better: higher score, then the [`Tie`] that goes first.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let a = if self.score.is_finite() {
            self.score
        } else {
            f64::NEG_INFINITY
        };
        let b = if other.score.is_finite() {
            other.score
        } else {
            f64::NEG_INFINITY
        };
        a.total_cmp(&b)
            .then_with(|| other.tie.order(self.tie))
            .then_with(|| other.ordinal.cmp(&self.ordinal))
    }
}

impl<'a> TopK<'a> {
    fn new(k: usize) -> Self {
        Self {
            k,
            heap: std::collections::BinaryHeap::with_capacity(k + 1),
        }
    }

    fn offer(&mut self, candidate: Candidate<'a>) {
        if self.k == 0 {
            return;
        }
        if self.heap.len() < self.k {
            self.heap.push(std::cmp::Reverse(candidate));
            return;
        }
        if let Some(std::cmp::Reverse(weakest)) = self.heap.peek() {
            if candidate > *weakest {
                self.heap.pop();
                self.heap.push(std::cmp::Reverse(candidate));
            }
        }
    }

    /// Weakest surviving score once the top-k buffer is full, else `-inf`.
    #[inline]
    fn threshold(&self) -> f64 {
        if self.heap.len() < self.k {
            f64::NEG_INFINITY
        } else {
            self.heap
                .peek()
                .map_or(f64::NEG_INFINITY, |std::cmp::Reverse(c)| {
                    if c.score.is_finite() {
                        c.score
                    } else {
                        f64::NEG_INFINITY
                    }
                })
        }
    }

    /// Best first.
    fn into_sorted(self) -> Vec<Candidate<'a>> {
        let mut out: Vec<Candidate<'a>> = self.heap.into_iter().map(|r| r.0).collect();
        out.sort_by(|a, b| b.cmp(a));
        out
    }
}

/// The hit a caller reads.
fn atom_hit(atom: &Record, score: f64) -> Value {
    // `json!` cannot carry NaN or Inf. A corrupt score is stored as zero
    // rather than aborting the query.
    let score = if score.is_finite() { score } else { 0.0 };
    let mut hit = json!({
        "field": "atom",
        "id": atom.get("id").cloned().unwrap_or(Value::Null),
        "kind": atom.get("kind").cloned().unwrap_or(Value::Null),
        "text": atom.get("text").cloned().unwrap_or(Value::Null),
        "ts": atom.get("ts").cloned().unwrap_or(Value::Null),
        "due_at": atom.get("due_at").cloned().unwrap_or(Value::Null),
        "entities": atom.get("entities").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
        "origin": record::origin_of(atom),
        "score": score,
    });
    // Where the claim was written, for an audit that reads a hit's lineage.
    if let Some(source) = atom.get("source").filter(|s| !s.is_null()) {
        hit["source"] = source.clone();
    }
    if let Some(labels) = atom.get(record::LABELS).filter(|l| l.is_array()) {
        hit[record::LABELS] = labels.clone();
    }
    hit
}

/// What two equal scores are told apart by, on the lexical, dense and
/// fused paths alike: the newer first write (`ts`) leads, then the field
/// and the id that sort first. Recall orders its ties the same way.
///
/// Newer first, because of two claims a question cannot tell apart the
/// later was written knowing the earlier, and because the shipped score
/// leans the same way: the lexical half-life lifts the newer of two equal
/// claims, so the tie never runs against it. A hit with no `ts` that
/// parses, a card's paragraph among them, follows every hit that has one.
/// The id makes the order total, so an answer does not depend on the
/// order its atoms were stored in.
#[derive(Debug, Clone, Copy)]
struct Tie<'a> {
    ts: Option<&'a str>,
    field: &'a str,
    id: &'a str,
}

impl<'a> Tie<'a> {
    fn of_atom(atom: &'a Record) -> Self {
        Self {
            ts: atom.get("ts").and_then(Value::as_str),
            field: "atom",
            id: atom.get("id").and_then(Value::as_str).unwrap_or(""),
        }
    }

    fn of_hit(hit: &'a Value) -> Self {
        Self {
            ts: hit["ts"].as_str(),
            field: hit["field"].as_str().unwrap_or(""),
            id: hit["id"].as_str().unwrap_or(""),
        }
    }

    /// `Less` when `self` goes first.
    fn order(self, other: Self) -> std::cmp::Ordering {
        // Read as instants: a caller's own stamp is stored as written, and
        // as text `00Z` sorts after `00.000Z`, the same instant.
        let written = |ts: Option<&str>| ts.and_then(clock::parse_millis);
        written(other.ts)
            .cmp(&written(self.ts))
            .then_with(|| self.field.cmp(other.field))
            .then_with(|| self.id.cmp(other.id))
    }
}

/// Finite scores sort as themselves. A missing score stays zero, which is
/// what a card or a partial record has always sorted as. NaN and Inf sort
/// last so they cannot outrank a real negative score.
fn hit_score(hit: &Value) -> f64 {
    match hit["score"].as_f64() {
        Some(score) if score.is_finite() => score,
        Some(_) => f64::NEG_INFINITY,
        None => 0.0,
    }
}

/// Score descending, then [`Tie`]: a total order.
fn sort_hits(hits: &mut [Value]) {
    hits.sort_by(|a, b| {
        hit_score(b)
            .total_cmp(&hit_score(a))
            .then_with(|| Tie::of_hit(a).order(Tie::of_hit(b)))
    });
}

/// What a search is asked, apart from how it is scored. `atoms` is any slice
/// that lends a [`Record`].
#[derive(Debug)]
pub struct Ask<'a, R = Record> {
    /// The seat card.
    pub user: &'a str,
    /// The workspace card.
    pub memory: &'a str,
    /// The live atoms to score.
    pub atoms: &'a [R],
    /// What was asked.
    pub query: &'a str,
    /// How many hits to return.
    pub limit: usize,
    /// The named set to stay inside, if any.
    pub set: Option<&'a str>,
    /// One kind, when the caller asked for it. Mail is omitted otherwise.
    pub kind: Option<&'a str>,
    /// The instant liveness and recency are measured against.
    pub now: &'a str,
}

impl<R> Clone for Ask<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> Copy for Ask<'_, R> {}

/// Whether this atom is in the answer: live scope, and mail only when named.
fn serves(atom: &Record, set: Option<&str>, kind: Option<&str>, now: &str) -> bool {
    record::is_live_at(atom, now)
        && atom_in_set(atom, set)
        && record::in_memory(atom.get("kind").and_then(Value::as_str).unwrap_or(""), kind)
}

/// The prefix-and-one-edit scan over a whole pack.
#[must_use]
pub fn search_linear<R: Borrow<Record>>(ask: &Ask<'_, R>) -> Vec<Value> {
    let documents: Vec<Vec<String>> = ask
        .atoms
        .iter()
        .map(|atom| atom_tokens(atom.borrow()))
        .collect();
    search_linear_with(ask, &documents)
}

/// [`search_linear`] over atoms the caller has already tokenised.
///
/// `documents[i]` is [`atom_tokens`] of `ask.atoms[i]`, the same list the
/// writer holds from building the index; an atom past the end of `documents`
/// is tokenised here. The scan then pays for the comparison alone.
#[must_use]
pub fn search_linear_with<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    documents: &[Vec<String>],
) -> Vec<Value> {
    search_linear_with_ranked(ask, documents, Rank::Fused)
}

/// [`search_linear_with`] with the caller's rank. Relevance mode drops
/// the half-life from the score the top k is chosen by. Trust and a due
/// bonus stay: neither is age.
#[must_use]
pub fn search_linear_with_ranked<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    documents: &[Vec<String>],
    rank: Rank,
) -> Vec<Value> {
    let Ask {
        user,
        memory,
        atoms,
        query,
        limit,
        set,
        kind,
        now,
    } = *ask;
    let asked = pieces(query);
    if asked.is_empty() {
        return Vec::new();
    }
    // The seat card outranks the workspace card at equal relevance, because a
    // standing preference applies wherever the question came from.
    let mut hits = file_hits("user", user, &asked, 0.5);
    hits.extend(file_hits("memory", memory, &asked, 0.25));

    let now_ms = clock::parse_millis(now);
    let max_age = match rank {
        Rank::Relevance => 0.0,
        Rank::Fused => 1.0,
    };
    let mut best = TopK::new(limit);
    let mut owned: Vec<String>;
    for (ordinal, atom) in atoms.iter().enumerate() {
        let atom: &Record = atom.borrow();
        let thresh = best.threshold();
        // Safe exact lower bound on relevance needed to beat `thresh`: an atom
        // without an explicit `trust` field has trust <= 1.0, age <= max_age,
        // and without `due_at` cannot get the +2.0 due bonus.
        let min_rel = if thresh.is_finite() && atom.get("trust").is_none() {
            let max_due = if atom.get("due_at").is_none() {
                0.0
            } else {
                2.0
            };
            (thresh - 0.1 - max_due - max_age).max(0.0)
        } else {
            0.0
        };
        if min_rel > (asked.len() as f64) * 4.0 + 1e-12 {
            continue;
        }
        if !serves(atom, set, kind, now) {
            continue;
        }
        let relevance = match documents.get(ordinal) {
            Some(tokens) => {
                // Fast upper bound over cached folded tokens: skips `atom_pieces`
                // allocation for >99% of non-matching or sub-threshold atoms
                // while preserving bit-identical stem-scaled scores.
                let upper = lexical_upper_bound(&asked, tokens, min_rel);
                if upper == 0.0 || (min_rel > 0.0 && upper + 1e-12 < min_rel) {
                    continue;
                }
                let have = atom_pieces(atom);
                lexical_term_score(&asked, tokens, &have)
            }
            None => {
                let have = atom_pieces(atom);
                owned = have.iter().map(|piece| piece.folded.clone()).collect();
                lexical_term_score(&asked, &owned, &have)
            }
        };
        if relevance == 0.0 {
            continue;
        }
        let due = record::is_due(atom, now);
        let ts = atom.get("ts").and_then(Value::as_str);
        let score = relevance
            + 0.1 * trust_of(atom)
            + age_weight_ms(ts, now_ms, rank)
            + if due { 2.0 } else { 0.0 };
        if !score.is_finite() {
            continue;
        }
        best.offer(Candidate {
            score,
            tie: Tie::of_atom(atom),
            ordinal,
        });
    }
    for candidate in best.into_sorted() {
        hits.push(atom_hit(atoms[candidate.ordinal].borrow(), candidate.score));
    }
    sort_hits(&mut hits);
    hits.truncate(limit);
    hits
}

fn atom_pieces(atom: &Record) -> Vec<Piece> {
    let text = atom.get("text").and_then(Value::as_str).unwrap_or("");
    let mut out = pieces(text);
    if let Some(Value::Array(items)) = atom.get("entities") {
        for item in items {
            let name = item
                .as_str()
                .map_or_else(|| item.to_string(), str::to_string);
            out.extend(pieces(&name));
        }
    }
    out
}

/// The tokens one atom is searchable by: its text and its entities.
///
/// Text and entities both go through [`tokens`], so an identifier in either
/// place keeps its joined form and its pieces. One definition, because the
/// corpus that counts terms and the document that is scored against those
/// counts have to agree about what a document is.
#[must_use]
pub fn atom_tokens(atom: &Record) -> Vec<String> {
    atom_pieces(atom)
        .into_iter()
        .map(|piece| piece.folded)
        .collect()
}

/// The pack scored by BM25 over `index`, a second ballot beside the scan.
/// `index` must have been built over `ask.atoms` in that order. Cards are
/// scored against the same corpus.
#[must_use]
pub fn search_bm25<R: Borrow<Record>>(ask: &Ask<'_, R>, index: &crate::bm25::Index) -> Vec<Value> {
    search_bm25_ranked(ask, index, Rank::Fused)
}

/// [`search_bm25`] with the caller's rank. Relevance mode drops the
/// half-life from the score the top k is chosen by.
#[must_use]
pub fn search_bm25_ranked<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
    rank: Rank,
) -> Vec<Value> {
    lexical_hits(ask, index, crate::bm25::Scorer::default(), rank)
}

/// Plain Okapi BM25, for a caller measuring against the formula.
#[must_use]
pub fn search_bm25_plain<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
) -> Vec<Value> {
    search_lexical(ask, index, crate::bm25::Scorer::Bm25)
}

/// The same, in the scoring family the caller names.
#[must_use]
pub fn search_lexical<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
    scorer: crate::bm25::Scorer,
) -> Vec<Value> {
    lexical_hits(ask, index, scorer, Rank::Fused)
}

fn stem_penalty_shares(have: &[Piece], asked: &[Piece], shares: &[f64]) -> f64 {
    let mut penalty = 0.0;
    for (piece, share) in asked.iter().zip(shares) {
        if !share.is_finite()
            || *share == 0.0
            || spelled_as_asked(piece, have)
            || !shares_stem(piece, have)
        {
            continue;
        }
        penalty += (1.0 - STEM_MATCH) * share;
    }
    penalty
}

struct CardQuery<'a> {
    index: &'a crate::bm25::Index,
    scorer: crate::bm25::Scorer,
    query: &'a [(String, f64)],
    asked: &'a [Piece],
    plain: bool,
}

/// Score each paragraph once. `tokens` and `pieces` used to each stem the
/// same lines, and the stem penalty scored the paragraph again per word.
fn push_card_hits(hits: &mut Vec<Value>, card: &CardQuery<'_>, field: &str, text: &str, bias: f64) {
    if text.is_empty() {
        return;
    }
    for para in paragraphs(text) {
        let have = pieces(&para);
        if have.is_empty() {
            continue;
        }
        let doc: Vec<String> = have.iter().map(|piece| piece.folded.clone()).collect();
        let shares = card.index.foreign_parts(card.scorer, card.query, &doc);
        let mut relevance: f64 = shares.iter().copied().sum();
        if !relevance.is_finite() || relevance == 0.0 {
            continue;
        }
        if card.plain {
            relevance = (relevance - stem_penalty_shares(&have, card.asked, &shares)).max(0.0);
        }
        if relevance == 0.0 || !relevance.is_finite() {
            continue;
        }
        let score = relevance + bias;
        if !score.is_finite() {
            continue;
        }
        hits.push(json!({
            "field": field,
            "id": Value::Null,
            "kind": field,
            "text": para,
            "score": score,
        }));
    }
}

fn lexical_hits<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
    scorer: crate::bm25::Scorer,
    rank: Rank,
) -> Vec<Value> {
    // Each word asked for once, which is the unweighted query written as a
    // weighted one so both paths score through the same code. The folded
    // form is the posting; the spelling is read again when the hit is weighed.
    let asked = pieces(ask.query);
    let weighted: Vec<(String, f64)> = asked
        .iter()
        .map(|piece| (piece.folded.clone(), 1.0))
        .collect();
    bm25_hits(ask, index, &weighted, &asked, scorer, rank)
}

/// How many of the first pass's hits the relevance model is estimated from.
const RM3_DOCS: usize = 10;

/// How many terms the model contributes.
const RM3_TERMS: usize = 10;

/// How much of the expanded query stays the words asked for.
const RM3_ALPHA: f64 = 0.5;

/// BM25 with the query expanded from its own first pass; see
/// [`crate::bm25::Index::expand`]. `documents` is the tokenised corpus the
/// index was built over, in that order.
#[must_use]
pub fn search_bm25_expanded<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
    documents: &[Vec<String>],
) -> Vec<Value> {
    let asked = pieces(ask.query);
    if asked.is_empty() || index.is_empty() {
        return Vec::new();
    }
    let qtoks: Vec<String> = asked.iter().map(|piece| piece.folded.clone()).collect();
    let mut first = index.score(&qtoks);
    let tie = |ordinal: usize| {
        ask.atoms
            .get(ordinal)
            .map(|atom| Tie::of_atom(atom.borrow()))
    };
    // The same total order a stable full sort uses, including the original
    // ordinal, so selecting the top [`RM3_DOCS`] names the same documents.
    let order = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1)
            .then_with(|| {
                tie(a.0)
                    .zip(tie(b.0))
                    .map_or(std::cmp::Ordering::Equal, |(x, y)| x.order(y))
            })
            .then_with(|| a.0.cmp(&b.0))
    };
    if first.len() > RM3_DOCS {
        first.select_nth_unstable_by(RM3_DOCS - 1, |a, b| order(a, b));
        first.truncate(RM3_DOCS);
    }
    first.sort_by(|a, b| order(a, b));
    let feedback: Vec<(&[String], f64)> = first
        .iter()
        .filter_map(|(ordinal, score)| {
            documents
                .get(*ordinal)
                .map(|tokens| (tokens.as_slice(), *score))
        })
        .collect();
    let expanded = index.expand(&qtoks, &feedback, RM3_TERMS, RM3_ALPHA);
    bm25_hits(
        ask,
        index,
        &expanded,
        &asked,
        crate::bm25::Scorer::default(),
        Rank::Fused,
    )
}

/// The hits a weighted query scores, cards and atoms together.
fn bm25_hits<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
    query: &[(String, f64)],
    asked: &[Piece],
    scorer: crate::bm25::Scorer,
    rank: Rank,
) -> Vec<Value> {
    let plain = plain_word_query(asked, query);
    let Ask {
        user,
        memory,
        atoms,
        query: _,
        limit,
        set,
        kind,
        now,
    } = *ask;
    if limit == 0 || query.is_empty() || index.is_empty() {
        return Vec::new();
    }

    let mut hits: Vec<Value> = Vec::new();
    let card = CardQuery {
        index,
        scorer,
        query,
        asked,
        plain,
    };
    for (field, text, bias) in [("user", user, 0.5), ("memory", memory, 0.25)] {
        push_card_hits(&mut hits, &card, field, text, bias);
    }

    // Only the best `limit` atoms are built; nothing below them can reach the
    // final cut past the cards.
    let now_ms = clock::parse_millis(now);
    let max_age = match rank {
        Rank::Relevance => 0.0,
        Rank::Fused => 1.0,
    };
    let mut best = TopK::new(limit);
    index.score_weighted_by_each(scorer, query, |ordinal, mut relevance| {
        let Some(atom) = atoms.get(ordinal) else {
            return;
        };
        let atom: &Record = atom.borrow();
        // Safe exact fast-skip: when an atom carries no explicit `trust` key,
        // `trust_of(atom)` is guaranteed <= 1.0 and `age_weight` <= `max_age`.
        let thresh = best.threshold();
        if thresh.is_finite() && relevance + 0.1 + max_age < thresh && atom.get("trust").is_none() {
            return;
        }
        if !serves(atom, set, kind, now) {
            return;
        }
        if plain && stemming() {
            let have = atom_pieces(atom);
            let penalty = stem_penalty(&have, asked, query, |term, weight| {
                index.term_share(scorer, ordinal, term, weight)
            });
            relevance = (relevance - penalty).max(0.0);
        }
        if !relevance.is_finite() || relevance == 0.0 {
            return;
        }
        let ts = atom.get("ts").and_then(Value::as_str);
        let score = relevance + 0.1 * trust_of(atom) + age_weight_ms(ts, now_ms, rank);
        if !score.is_finite() {
            return;
        }
        best.offer(Candidate {
            score,
            tie: Tie::of_atom(atom),
            ordinal,
        });
    });
    for candidate in best.into_sorted() {
        hits.push(atom_hit(atoms[candidate.ordinal].borrow(), candidate.score));
    }

    sort_hits(&mut hits);
    hits.truncate(limit);
    hits
}

/// [`search_bm25_ranked`] accelerated with Block-Max WAND pruning when the
/// caller already knows a sound upper bound `max_trust` across `ask.atoms`.
#[must_use]
pub fn search_bm25_ranked_bounded<R: Borrow<Record>>(
    ask: &Ask<'_, R>,
    index: &crate::bm25::Index,
    rank: Rank,
    max_trust: f64,
) -> Vec<Value> {
    let asked = pieces(ask.query);
    if ask.limit == 0 || asked.is_empty() || index.is_empty() {
        return Vec::new();
    }
    let query: Vec<(String, f64)> = asked
        .iter()
        .map(|piece| (piece.folded.clone(), 1.0))
        .collect();
    let plain = plain_word_query(&asked, &query);
    let Ask {
        user,
        memory,
        atoms,
        query: _,
        limit,
        set,
        kind,
        now,
    } = *ask;
    let scorer = crate::bm25::Scorer::default();
    let mut hits: Vec<Value> = Vec::new();
    let card = CardQuery {
        index,
        scorer,
        query: &query,
        asked: &asked,
        plain,
    };
    for (field, text, bias) in [("user", user, 0.5), ("memory", memory, 0.25)] {
        push_card_hits(&mut hits, &card, field, text, bias);
    }
    let now_ms = clock::parse_millis(now);
    let max_age = match rank {
        Rank::Relevance => 0.0,
        Rank::Fused => 1.0,
    };
    let max_extra = 0.1 * max_trust.max(1.0) + max_age;
    let mut best = TopK::new(limit);
    index.score_top_k_weighted_by(scorer, &query, max_extra, |ordinal, mut relevance| {
        if let Some(atom) = atoms.get(ordinal) {
            let atom: &Record = atom.borrow();
            let thresh = best.threshold();
            if !(thresh.is_finite()
                && relevance + 0.1 + max_age < thresh
                && atom.get("trust").is_none())
                && serves(atom, set, kind, now)
            {
                if plain && stemming() {
                    let have = atom_pieces(atom);
                    let penalty = stem_penalty(&have, &asked, &query, |term, weight| {
                        index.term_share(scorer, ordinal, term, weight)
                    });
                    relevance = (relevance - penalty).max(0.0);
                }
                if relevance.is_finite() && relevance > 0.0 {
                    let ts = atom.get("ts").and_then(Value::as_str);
                    let score = relevance + 0.1 * trust_of(atom) + age_weight_ms(ts, now_ms, rank);
                    if score.is_finite() {
                        best.offer(Candidate {
                            score,
                            tie: Tie::of_atom(atom),
                            ordinal,
                        });
                    }
                }
            }
        }
        best.threshold()
    });
    for candidate in best.into_sorted() {
        hits.push(atom_hit(atoms[candidate.ordinal].borrow(), candidate.score));
    }
    sort_hits(&mut hits);
    hits.truncate(limit);
    hits
}

/// Dot product of two learned sparse vectors, both ascending by index.
#[must_use]
pub fn sparse_dot(left: &[(u32, f32)], right: &[(u32, f32)]) -> f64 {
    let (mut here, mut there) = (0usize, 0usize);
    let mut total = 0.0f64;
    while here < left.len() && there < right.len() {
        match left[here].0.cmp(&right[there].0) {
            std::cmp::Ordering::Less => here += 1,
            std::cmp::Ordering::Greater => there += 1,
            std::cmp::Ordering::Equal => {
                total += f64::from(left[here].1) * f64::from(right[there].1);
                here += 1;
                there += 1;
            }
        }
    }
    total
}

/// Cosine between two vectors, zero when either is empty or non-finite.
/// Normalised here: a stored vector is not assumed unit length.
#[must_use]
pub fn cosine(left: &[f32], right: &[f32]) -> f64 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    // Accumulate across four independent lanes so LLVM can auto-vectorize with
    // SIMD FMA. Because f32::MAX^2 (~1.15e77) is far below f64::MAX (~1.8e308),
    // any NaN or Inf input strictly produces a non-finite norm checked below.
    let mut d0 = 0.0_f64;
    let mut d1 = 0.0_f64;
    let mut d2 = 0.0_f64;
    let mut d3 = 0.0_f64;
    let mut l0 = 0.0_f64;
    let mut l1 = 0.0_f64;
    let mut l2 = 0.0_f64;
    let mut l3 = 0.0_f64;
    let mut r0 = 0.0_f64;
    let mut r1 = 0.0_f64;
    let mut r2 = 0.0_f64;
    let mut r3 = 0.0_f64;
    let lc = left.chunks_exact(4);
    let rc = right.chunks_exact(4);
    let lrem = lc.remainder();
    let rrem = rc.remainder();
    for (a, b) in lc.zip(rc) {
        let (a0, a1, a2, a3) = (
            f64::from(a[0]),
            f64::from(a[1]),
            f64::from(a[2]),
            f64::from(a[3]),
        );
        let (b0, b1, b2, b3) = (
            f64::from(b[0]),
            f64::from(b[1]),
            f64::from(b[2]),
            f64::from(b[3]),
        );
        d0 += a0 * b0;
        d1 += a1 * b1;
        d2 += a2 * b2;
        d3 += a3 * b3;
        l0 += a0 * a0;
        l1 += a1 * a1;
        l2 += a2 * a2;
        l3 += a3 * a3;
        r0 += b0 * b0;
        r1 += b1 * b1;
        r2 += b2 * b2;
        r3 += b3 * b3;
    }
    let mut dot = (d0 + d1) + (d2 + d3);
    let mut left_norm = (l0 + l1) + (l2 + l3);
    let mut right_norm = (r0 + r1) + (r2 + r3);
    for (&a, &b) in lrem.iter().zip(rrem) {
        let (a, b) = (f64::from(a), f64::from(b));
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if !dot.is_finite()
        || !left_norm.is_finite()
        || !right_norm.is_finite()
        || left_norm <= 0.0
        || right_norm <= 0.0
    {
        return 0.0;
    }
    let out = dot / (left_norm.sqrt() * right_norm.sqrt());
    if out.is_finite() {
        out
    } else {
        0.0
    }
}

/// Cosine when `left`'s L2 norm (`left_norm`) has already been verified finite and > 0.
#[inline]
fn cosine_with_left_norm(left: &[f32], left_norm: f64, right: &[f32]) -> f64 {
    if left.len() != right.len() {
        return 0.0;
    }
    let mut d0 = 0.0_f64;
    let mut d1 = 0.0_f64;
    let mut d2 = 0.0_f64;
    let mut d3 = 0.0_f64;
    let mut r0 = 0.0_f64;
    let mut r1 = 0.0_f64;
    let mut r2 = 0.0_f64;
    let mut r3 = 0.0_f64;
    let lc = left.chunks_exact(4);
    let rc = right.chunks_exact(4);
    let lrem = lc.remainder();
    let rrem = rc.remainder();
    for (a, b) in lc.zip(rc) {
        let (a0, a1, a2, a3) = (
            f64::from(a[0]),
            f64::from(a[1]),
            f64::from(a[2]),
            f64::from(a[3]),
        );
        let (b0, b1, b2, b3) = (
            f64::from(b[0]),
            f64::from(b[1]),
            f64::from(b[2]),
            f64::from(b[3]),
        );
        d0 += a0 * b0;
        d1 += a1 * b1;
        d2 += a2 * b2;
        d3 += a3 * b3;
        r0 += b0 * b0;
        r1 += b1 * b1;
        r2 += b2 * b2;
        r3 += b3 * b3;
    }
    let mut dot = (d0 + d1) + (d2 + d3);
    let mut right_norm_sq = (r0 + r1) + (r2 + r3);
    for (&a, &b) in lrem.iter().zip(rrem) {
        let (a, b) = (f64::from(a), f64::from(b));
        dot += a * b;
        right_norm_sq += b * b;
    }
    if !dot.is_finite() || !right_norm_sq.is_finite() || right_norm_sq <= 0.0 {
        return 0.0;
    }
    let out = dot / (left_norm * right_norm_sq.sqrt());
    if out.is_finite() {
        out
    } else {
        0.0
    }
}

/// The vector an atom carries, if it carries one.
#[must_use]
pub fn embedding_of(atom: &Record) -> Option<Vec<f32>> {
    let items = atom.get("embedding")?.as_array()?;
    let vector: Vec<f32> = items
        .iter()
        .filter_map(|v| v.as_f64().map(|f| f as f32))
        .collect();
    (vector.len() == items.len() && !vector.is_empty()).then_some(vector)
}

/// Late interaction (MaxSim): for each query token the best document token,
/// summed. Zero when either side has no tokens.
#[must_use]
pub fn max_sim(query: &[Vec<f32>], document: &[Vec<f32>]) -> f64 {
    if query.is_empty() || document.is_empty() {
        return 0.0;
    }
    // Norms are a property of each token, not of the pair. Recomputing them
    // inside every cosine was the whole inner product.
    let qn: Vec<f64> = query.iter().map(|term| l2_sq(term)).collect();
    let dn: Vec<f64> = document.iter().map(|token| l2_sq(token)).collect();
    let mut total = 0.0;
    for (term, &left_sq) in query.iter().zip(&qn) {
        let mut best = f64::MIN;
        for (token, &right_sq) in document.iter().zip(&dn) {
            let score = cosine_known_norms(term, left_sq, token, right_sq);
            if score > best {
                best = score;
            }
        }
        if best > f64::MIN {
            total += best;
        }
    }
    total
}

fn l2_sq(v: &[f32]) -> f64 {
    let mut n0 = 0.0f64;
    let mut n1 = 0.0f64;
    let mut n2 = 0.0f64;
    let mut n3 = 0.0f64;
    let chunks = v.chunks_exact(4);
    let rem = chunks.remainder();
    for a in chunks {
        let (a0, a1, a2, a3) = (
            f64::from(a[0]),
            f64::from(a[1]),
            f64::from(a[2]),
            f64::from(a[3]),
        );
        n0 += a0 * a0;
        n1 += a1 * a1;
        n2 += a2 * a2;
        n3 += a3 * a3;
    }
    let mut norm = (n0 + n1) + (n2 + n3);
    for &a in rem {
        let a = f64::from(a);
        norm += a * a;
    }
    norm
}

fn dot_f64(left: &[f32], right: &[f32]) -> f64 {
    let mut d0 = 0.0f64;
    let mut d1 = 0.0f64;
    let mut d2 = 0.0f64;
    let mut d3 = 0.0f64;
    let lc = left.chunks_exact(4);
    let rc = right.chunks_exact(4);
    let lrem = lc.remainder();
    let rrem = rc.remainder();
    for (a, b) in lc.zip(rc) {
        d0 += f64::from(a[0]) * f64::from(b[0]);
        d1 += f64::from(a[1]) * f64::from(b[1]);
        d2 += f64::from(a[2]) * f64::from(b[2]);
        d3 += f64::from(a[3]) * f64::from(b[3]);
    }
    let mut dot = (d0 + d1) + (d2 + d3);
    for (&a, &b) in lrem.iter().zip(rrem) {
        dot += f64::from(a) * f64::from(b);
    }
    dot
}

fn cosine_known_norms(left: &[f32], left_sq: f64, right: &[f32], right_sq: f64) -> f64 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    if !left_sq.is_finite() || !right_sq.is_finite() || left_sq <= 0.0 || right_sq <= 0.0 {
        return 0.0;
    }
    let dot = dot_f64(left, right);
    if !dot.is_finite() {
        return 0.0;
    }
    let out = dot / (left_sq.sqrt() * right_sq.sqrt());
    if out.is_finite() {
        out
    } else {
        0.0
    }
}

/// The dense ballot. Atoms without a stored vector are skipped, not scored
/// zero: a missing encoder is not a vote.
///
/// The order is cosine plus a tenth of trust. Age is not in the score.
/// A client reads `dense_rank` as the encoder's order, and one day of
/// the fourteen-day half-life is about the gap between the first cosine
/// and the fifth. The lexical ballots still add that half-life, and the
/// fuse reads those scores.
#[must_use]
pub fn search_dense<R: Borrow<Record>>(ask: &Ask<'_, R>, query: &[f32]) -> Vec<Value> {
    search_dense_at(ask, query, |ordinal| {
        ask.atoms
            .get(ordinal)
            .and_then(|atom| embedding_of(atom.borrow()))
    })
}

/// [`search_dense`] when the caller can produce atom `ordinal`'s floats.
/// A missing vector is skipped, the same as a record with no array.
/// The closure may be called again for a hit that is kept, to record the
/// cosine.
#[must_use]
pub fn search_dense_at<R, F>(ask: &Ask<'_, R>, query: &[f32], mut vector_at: F) -> Vec<Value>
where
    R: Borrow<Record>,
    F: FnMut(usize) -> Option<Vec<f32>>,
{
    search_dense_ref(ask, query, |ordinal| {
        vector_at(ordinal).map(std::borrow::Cow::Owned)
    })
}

/// Zero-copy [`search_dense_at`] accepting borrowed or owned float slices.
#[must_use]
pub fn search_dense_ref<'a, R, F>(ask: &Ask<'_, R>, query: &[f32], mut vector_at: F) -> Vec<Value>
where
    R: Borrow<Record>,
    F: FnMut(usize) -> Option<std::borrow::Cow<'a, [f32]>>,
{
    let Ask {
        atoms,
        limit,
        set,
        kind,
        now,
        ..
    } = *ask;
    if query.is_empty() {
        return Vec::new();
    }
    let query_norm_sq: f64 = query.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    if !query_norm_sq.is_finite() || query_norm_sq <= 0.0 {
        return Vec::new();
    }
    let query_norm = query_norm_sq.sqrt();
    let mut best = TopK::new(limit);
    for (ordinal, atom) in atoms.iter().enumerate() {
        let atom: &Record = atom.borrow();
        if !serves(atom, set, kind, now) {
            continue;
        }
        let Some(vector) = vector_at(ordinal) else {
            continue;
        };
        let relevance = cosine_with_left_norm(query, query_norm, vector.as_ref());
        if relevance <= 0.0 {
            continue;
        }
        // No recency here: a client reads `dense_rank` as the encoder's
        // order, and one day of age moves `recency` by about 0.05, the
        // usual distance between the first cosine and the fifth.
        best.offer(Candidate {
            score: relevance + 0.1 * trust_of(atom),
            tie: Tie::of_atom(atom),
            ordinal,
        });
    }
    let mut hits: Vec<Value> = best
        .into_sorted()
        .into_iter()
        .map(|c| {
            let atom: &Record = atoms[c.ordinal].borrow();
            let mut hit = atom_hit(atom, c.score);
            // The plain cosine, without the tenth of trust added to the
            // score: one scale a client can set a floor on.
            let plain = c.score - 0.1 * trust_of(atom);
            hit["cosine"] = json!((plain * 10_000.0).round() / 10_000.0);
            hit
        })
        .collect();
    sort_hits(&mut hits);
    hits.truncate(limit);
    hits
}

/// Carry the dense ballot's rank (from 1) and cosine onto the fused hits
/// it named. The fuse keeps the first ballot's copy of a hit, so without
/// this a client cannot tell a hit the encoder ranked first from one it
/// barely named. A client that admits a hit sharing no word with the
/// question reads these two fields.
pub fn mark_dense(fused: &mut [Value], dense: &[Value]) {
    let ranks: std::collections::HashMap<String, (usize, Option<f64>)> = dense
        .iter()
        .enumerate()
        .map(|(i, hit)| (hit_key_of(hit), (i + 1, hit["cosine"].as_f64())))
        .collect();
    for hit in fused.iter_mut() {
        let Some((rank, cos)) = ranks.get(&hit_key_of(hit)).copied() else {
            continue;
        };
        if let Some(object) = hit.as_object_mut() {
            object.insert("dense_rank".into(), json!(rank));
            if let Some(cos) = cos {
                object.insert("cosine".into(), json!(cos));
            }
        }
    }
}

/// Live atoms whose review is due; these lead the answer regardless of query.
#[must_use]
pub fn due_hits<R: Borrow<Record>>(atoms: &[R], set: Option<&str>, now: &str) -> Vec<Value> {
    let mut hits: Vec<Value> = atoms
        .iter()
        .map(|atom| -> &Record { atom.borrow() })
        .filter(|atom| {
            record::is_live(atom, now)
                && atom_in_set(atom, set)
                && record::in_memory(atom.get("kind").and_then(Value::as_str).unwrap_or(""), None)
                && record::is_due(atom, now)
        })
        .map(|atom| {
            let ts = atom.get("ts").and_then(Value::as_str);
            json!({
                "field": "atom",
                "id": atom.get("id").cloned().unwrap_or(Value::Null),
                "kind": atom.get("kind").cloned().unwrap_or(Value::Null),
                "text": atom.get("text").and_then(Value::as_str).unwrap_or(""),
                "ts": ts,
                "due_at": atom.get("due_at").cloned().unwrap_or(Value::Null),
                "score": 2.0 + 0.1 * trust_of(atom) + recency(ts, now),
            })
        })
        .collect();
    sort_hits(&mut hits);
    hits
}

fn hit_key(hit: &Value) -> (String, String) {
    (
        hit["field"].as_str().unwrap_or("").to_string(),
        hit["id"].as_str().unwrap_or("").to_string(),
    )
}

/// Put the due hits first, then the ranked ones, dropping repeats.
///
/// Due leads because a review-clock hit is not a relevance claim the model
/// is allowed to bury. It does not lead all the way: a due set larger than
/// the window used to take the whole window, and with 63 atoms due against
/// the default limit of 10 every query returned the same ten rows at the
/// same score, the nonsense ones included. The ranked list was computed and
/// then thrown away.
///
/// So due takes at most half the window while there is anything ranked to
/// put in the other half, and it takes the rest only when relevance has
/// nothing left to offer.
#[must_use]
pub fn front_due(due: Vec<Value>, ranked: Vec<Value>, limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let due_room = if ranked.is_empty() {
        limit
    } else {
        limit.div_ceil(2)
    };
    let mut seen = std::collections::HashSet::new();
    let mut unique_due: Vec<Value> = Vec::new();
    for hit in due {
        if seen.insert(hit_key(&hit)) {
            unique_due.push(hit);
        }
    }
    let spare = unique_due.split_off(due_room.min(unique_due.len()));
    let mut out = unique_due;
    for hit in ranked {
        if out.len() >= limit {
            break;
        }
        if seen.insert(hit_key(&hit)) {
            out.push(hit);
        }
    }
    // Relevance had its half and did not fill it; the clock takes the rest.
    // These were deduped on the way in, so they need no second check.
    for hit in spare {
        if out.len() >= limit {
            break;
        }
        out.push(hit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_dense_carries_the_encoders_rank_and_cosine() {
        let mut fused = vec![
            json!({"field": "atom", "id": "a", "score": 3.0}),
            json!({"field": "atom", "id": "b", "score": 2.0}),
            json!({"field": "atom", "id": "c", "score": 1.0}),
        ];
        let dense = vec![
            json!({"field": "atom", "id": "c", "score": 0.9, "cosine": 0.71}),
            json!({"field": "atom", "id": "a", "score": 0.5, "cosine": 0.32}),
        ];
        mark_dense(&mut fused, &dense);
        assert_eq!(fused[0]["dense_rank"], json!(2));
        assert_eq!(fused[0]["cosine"], json!(0.32));
        assert!(fused[1].get("dense_rank").is_none());
        assert!(fused[1].get("cosine").is_none());
        assert_eq!(fused[2]["dense_rank"], json!(1));
        assert_eq!(fused[2]["cosine"], json!(0.71));
    }

    /// A client reads `dense_rank` as the encoder's order. Weeks of age
    /// must not put a weaker cosine ahead of a closer one: one day of the
    /// fourteen-day half-life is about the gap between the first cosine
    /// and the fifth.
    #[test]
    fn an_older_closer_atom_leads_the_dense_rank() {
        let query = [1.0f32, 0.0];
        // Four weeks before NOW. The closer vector is nearly the query.
        // The fresh one is a weaker cosine, close enough that recency
        // 0.25 against 1.0 reverses them when age is added to the score.
        let weaker = atom(json!({
            "id": "weaker",
            "kind": "lesson",
            "text": "the newer claim",
            "ts": NOW,
            "trust": 1.0,
            "embedding": [0.94, 0.341],
        }));
        let closer = atom(json!({
            "id": "closer",
            "kind": "lesson",
            "text": "the older claim",
            "ts": "2025-12-04T00:00:00.000Z",
            "trust": 1.0,
            "embedding": [1.0, 0.08],
        }));
        let atoms = [weaker, closer];
        let hits = search_dense(&ask("", "", &atoms, "", 10, None), &query);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(
            hits[0]["cosine"].as_f64().unwrap() > hits[1]["cosine"].as_f64().unwrap(),
            "the first dense hit is the closer cosine: {hits:?}"
        );
        assert_eq!(hits[0]["id"], "closer", "{hits:?}");
        assert_eq!(hits[0]["ts"], "2025-12-04T00:00:00.000Z");
        assert_eq!(hits[1]["id"], "weaker");
        // Trust stays in the score. Age does not: the score is the cosine
        // plus a tenth of trust, not that plus a half-life.
        let score = hits[0]["score"].as_f64().unwrap();
        let cos = hits[0]["cosine"].as_f64().unwrap();
        assert!(
            (score - (cos + 0.1)).abs() < 1e-3,
            "dense score {score} is cosine {cos} plus trust, without age"
        );
    }

    #[test]
    fn a_hit_carries_its_claims_source_when_it_has_one() {
        let with = json!({"id": "a", "kind": "lesson", "text": "t",
            "source": {"harness": "acme", "host": "brio"}})
        .as_object()
        .unwrap()
        .clone();
        let hit = atom_hit(&with, 1.0);
        assert_eq!(hit["source"]["harness"], "acme");
        let without = json!({"id": "b", "kind": "lesson", "text": "t"})
            .as_object()
            .unwrap()
            .clone();
        assert!(atom_hit(&without, 1.0).get("source").is_none());
        assert_eq!(atom_hit(&without, 1.0)["origin"], json!("unknown"));
    }

    #[test]
    fn an_authoritative_tool_echo_ranks_below_a_user_declaration() {
        let text = "prefer ripgrep";
        let echo = json!({
            "id": "echo",
            "kind": "lesson",
            "text": text,
            "origin": "tool-echo",
            "content": "authoritative",
            "trust": 1.0,
            "ts": NOW,
        })
        .as_object()
        .unwrap()
        .clone();
        let user = json!({
            "id": "user",
            "kind": "lesson",
            "text": text,
            "origin": "user-declared",
            "content": "authoritative",
            "trust": 1.0,
            "ts": NOW,
        })
        .as_object()
        .unwrap()
        .clone();
        let atoms = [echo, user];
        let hits = search_linear(&ask("", "", &atoms, "ripgrep", 10, None));
        let ids: Vec<&str> = hits
            .iter()
            .filter(|h| h["field"] == "atom")
            .filter_map(|h| h["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["user", "echo"], "{hits:?}");
        assert_eq!(
            hits.iter().find(|h| h["id"] == "echo").unwrap()["origin"],
            "tool-echo"
        );
    }

    /// The scan over cached tokens is the scan, entities and a partial list
    /// included.
    #[test]
    fn the_scan_over_cached_tokens_is_the_scan() {
        let atoms: Vec<Record> = (0..60)
            .map(|n| {
                json!({
                    "id": format!("atom-{n:02}"),
                    "kind": "conclusion",
                    "text": if n % 3 == 0 { "prefer ripgrep for search" } else { "the lease token holder" },
                    "entities": if n % 4 == 0 { json!(["ripgrep", "Search-Tool"]) } else { json!([]) },
                    "ts": "2026-09-10T00:00:00Z",
                })
                .as_object()
                .expect("object")
                .clone()
            })
            .collect();
        let asked = Ask {
            user: "",
            memory: "",
            atoms: &atoms,
            query: "ripgrp search tool",
            limit: 15,
            set: None,
            kind: None,
            now: "2026-09-10T00:00:00Z",
        };
        let fresh = search_linear(&asked);
        let documents: Vec<Vec<String>> = atoms.iter().map(atom_tokens).collect();
        assert_eq!(search_linear_with(&asked, &documents), fresh);
        // A partial token list falls back per atom rather than skipping them.
        assert_eq!(search_linear_with(&asked, &documents[..7]), fresh);
        assert!(!fresh.is_empty());
    }

    /// The bounded heap gives the list the full sort gives, ties included:
    /// written times in both stamp forms, and none at all.
    #[test]
    fn the_bounded_heap_agrees_with_the_full_sort() {
        let stamps = [
            None,
            Some("2026-03-01T00:00:00.000Z"),
            Some("2026-03-01T00:00:00Z"),
            Some("2026-02-01T00:00:00.000Z"),
        ];
        let atoms: Vec<Record> = (0..200)
            .map(|n| {
                let mut atom = json!({
                    "id": format!("atom-{:03}", (n * 37) % 200),
                    "kind": "conclusion",
                    "text": "lease token holder",
                })
                .as_object()
                .expect("object")
                .clone();
                if let Some(ts) = stamps[n % stamps.len()] {
                    atom.insert("ts".into(), json!(ts));
                }
                atom
            })
            .collect();
        // Scores with plenty of ties, and a few negatives that must lose.
        let score_of = |n: usize| ((n % 7) as f64) - 1.0;
        for k in [0usize, 1, 5, 20, 199, 200, 500] {
            let mut best = TopK::new(k);
            for (ordinal, atom) in atoms.iter().enumerate() {
                best.offer(Candidate {
                    score: score_of(ordinal),
                    tie: Tie::of_atom(atom),
                    ordinal,
                });
            }
            let mut fast: Vec<Value> = best
                .into_sorted()
                .into_iter()
                .map(|c| atom_hit(&atoms[c.ordinal], c.score))
                .collect();
            sort_hits(&mut fast);

            let mut slow: Vec<Value> = atoms
                .iter()
                .enumerate()
                .map(|(ordinal, atom)| atom_hit(atom, score_of(ordinal)))
                .collect();
            sort_hits(&mut slow);
            slow.truncate(k);
            assert_eq!(fast, slow, "k = {k}");
        }
    }

    /// The point of late interaction: a question whose terms are answered in
    /// different parts of one document, which pooling averages away.
    #[test]
    fn late_interaction_sums_the_best_match_for_each_query_term() {
        let a = vec![1.0f32, 0.0, 0.0];
        let b = vec![0.0f32, 1.0, 0.0];
        let c = vec![0.0f32, 0.0, 1.0];
        // Both query terms are matched exactly, in different tokens.
        let scored = max_sim(&[a.clone(), b.clone()], &[c.clone(), a.clone(), b.clone()]);
        assert!((scored - 2.0).abs() < 1e-9, "{scored}");
        // One matched, one absent.
        let half = max_sim(&[a.clone(), b.clone()], &[a.clone(), c.clone()]);
        assert!(half < scored, "{half} vs {scored}");
        assert_eq!(max_sim(&[], std::slice::from_ref(&a)), 0.0);
        assert_eq!(max_sim(std::slice::from_ref(&a), &[]), 0.0);
        let long_q = vec![0.2f32, -0.4, 0.6, 0.1, 0.3, -0.2, 0.8];
        let long_d = vec![0.1f32, 0.2, -0.3, 0.7, 0.0, 0.4, -0.1];
        let cached = max_sim(std::slice::from_ref(&long_q), std::slice::from_ref(&long_d));
        let direct = cosine(&long_q, &long_d);
        assert!(
            (cached - direct).abs() <= 1e-12,
            "cached norms {cached} vs cosine {direct}"
        );
        assert_eq!(cosine(&[f32::NAN, 1.0], &[1.0, 0.0]), 0.0);
        assert!(search_dense(&ask("", "", &[], "q", 5, None), &[f32::NAN, 1.0]).is_empty());
    }

    /// A hit with a key and a score, for the fusion tests.
    fn scored(id: &str, score: f64) -> Value {
        json!({ "field": "atom", "id": id, "text": id, "score": score })
    }

    /// A question about a wedding finds a text that says weddings, which is
    /// the whole reason a lexical retriever stems.
    #[test]
    fn a_question_finds_the_other_form_of_the_word() {
        let asked = tokens("what did she say about the wedding");
        let said = tokens("we talked about weddings and rings");
        assert!(
            asked.iter().any(|t| said.contains(t)),
            "{asked:?} shares nothing with {said:?}"
        );
    }

    /// Both sides fold or neither.
    #[test]
    fn the_index_and_the_query_fold_the_same_way() {
        let index = atom_tokens(
            json!({ "text": "the parser reads manifests", "kind": "conclusion" })
                .as_object()
                .expect("object"),
        );
        for term in tokens("which manifest does the parser read") {
            if term == "manifest" || term == "parser" || term == "read" {
                assert!(index.contains(&term), "{term} is not in {index:?}");
            }
        }
    }

    fn form_pair() -> Vec<Record> {
        let claim = |id, text| {
            atom(json!({
                "id": id,
                "kind": "lesson",
                "text": text,
                "ts": NOW,
                "trust": 1.0,
            }))
        };
        // `a-stem` sorts ahead of `z-exact` when the scores tie, so a tie
        // would report the stem as the winner.
        vec![
            claim("a-stem", "ridge narrated video"),
            claim("z-exact", "ridge narration video"),
            claim("m-none", "pottery wheel glaze"),
        ]
    }

    fn lexical_orders(atoms: &[Record], query: &str) -> (Vec<Value>, Vec<Value>) {
        let documents: Vec<Vec<String>> = atoms.iter().map(atom_tokens).collect();
        let index = crate::bm25::Index::build(documents.iter().map(Vec::as_slice));
        let asked = ask("", "", atoms, query, 10, None);
        let linear = search_linear_with(&asked, &documents);
        let terms = search_bm25(&asked, &index);
        (linear, terms)
    }

    fn ids_of(hits: &[Value]) -> Vec<&str> {
        hits.iter().filter_map(|hit| hit["id"].as_str()).collect()
    }

    fn score_of(hits: &[Value], id: &str) -> f64 {
        hits.iter()
            .find(|hit| hit["id"].as_str() == Some(id))
            .and_then(|hit| hit["score"].as_f64())
            .unwrap_or(0.0)
    }

    /// `narration` and `narrated` are one word. A query written as either
    /// form returns the record stored as the other, and leaves out a record
    /// that shares no word.
    #[test]
    fn a_query_for_one_form_finds_the_record_stored_as_another() {
        assert_eq!(
            fold("narration"),
            fold("narrated"),
            "narration and narrated share a stem"
        );
        let atoms = form_pair();
        for query in ["narration", "narrated"] {
            let (linear, terms) = lexical_orders(&atoms, query);
            for (path, hits) in [("scan", &linear), ("bm25", &terms)] {
                let ids = ids_of(hits);
                assert!(
                    ids.contains(&"z-exact"),
                    "{path} {query} missed the narration record: {ids:?}"
                );
                assert!(
                    ids.contains(&"a-stem"),
                    "{path} {query} missed the narrated record: {ids:?}"
                );
                assert!(
                    !ids.contains(&"m-none"),
                    "{path} {query} kept an unrelated record: {ids:?}"
                );
            }
        }
    }

    /// The record that spells the word as asked ranks above the other form.
    /// The stem's id would win a tie, so this is the weight, not the id.
    #[test]
    fn an_exact_spelling_ranks_above_a_stem_only_match() {
        let atoms = form_pair();
        for (query, exact, stemmed) in [
            ("narration", "z-exact", "a-stem"),
            ("narrated", "a-stem", "z-exact"),
        ] {
            let (linear, terms) = lexical_orders(&atoms, query);
            for (path, hits) in [("scan", &linear), ("bm25", &terms)] {
                let ids = ids_of(hits);
                assert_eq!(ids.first().copied(), Some(exact), "{path} {query}: {ids:?}");
                assert!(
                    score_of(hits, exact) > score_of(hits, stemmed),
                    "{path} {query}: exact {} vs stem {}",
                    score_of(hits, exact),
                    score_of(hits, stemmed)
                );
            }
        }
    }

    /// A query that shares some of its words, including another form of one
    /// of them, keeps that record. A record that shares nothing stays out.
    #[test]
    fn a_partial_word_overlap_stays_ranked() {
        let claim = |id, text| {
            atom(json!({
                "id": id,
                "kind": "lesson",
                "text": text,
                "ts": NOW,
                "trust": 1.0,
            }))
        };
        let atoms = vec![
            claim("a-one", "quarry stones"),
            claim("b-some", "ridge narrated marker"),
            claim("c-all", "ridge narration quarry"),
            claim("d-none", "pottery wheel glaze"),
        ];
        let (linear, terms) = lexical_orders(&atoms, "ridge narration quarry");
        for (path, hits) in [("scan", &linear), ("bm25", &terms)] {
            let ids = ids_of(hits);
            assert_eq!(
                ids,
                vec!["c-all", "b-some", "a-one"],
                "{path} dropped a partial overlap: {ids:?}"
            );
        }
    }

    /// A stemmer is for words. The joined identifier is a name, and stripping
    /// a suffix off it merges two distinct things. A word split out of it
    /// may fold.
    #[test]
    fn a_name_is_not_stemmed() {
        let notes = tokens("deed-patch-notes");
        assert!(
            notes.iter().any(|token| token == "deed-patch-notes"),
            "{notes:?}"
        );
        assert_eq!(fold("deed-patch-notes"), "deed-patch-notes");
        let hash = tokens("sha256:abc");
        assert!(hash.iter().any(|token| token == "sha256"), "{hash:?}");
        assert_eq!(fold("sha256"), "sha256");
        let version = tokens("v0_9_3");
        assert!(version.iter().any(|token| token == "v0_9_3"), "{version:?}");
        assert_eq!(fold("v0_9_3"), "v0_9_3");
        let utf = tokens("utf8");
        assert!(utf.iter().any(|token| token == "utf8"), "{utf:?}");
        assert_eq!(fold("utf8"), "utf8");
    }

    /// `list_scans` and `list scans` share the words, and the identifier is
    /// still there for a query that spells it that way. The same split joins
    /// `SHA-1` with `sha1` and `HTTP/2` with `http2`.
    #[test]
    fn an_identifier_matches_its_words_and_its_joined_form() {
        let scans = tokens("list_scans");
        assert!(scans.iter().any(|token| token == "list_scans"), "{scans:?}");
        for word in tokens("list scans") {
            assert!(scans.contains(&word), "{word} missing from {scans:?}");
        }
        let camel = tokens("listScans");
        assert!(camel.iter().any(|token| token == "listscans"), "{camel:?}");
        for word in tokens("list scans") {
            assert!(camel.contains(&word), "{word} missing from {camel:?}");
        }
        let response = tokens("HTTPResponse");
        assert!(response.iter().any(|token| token == "http"), "{response:?}");
        assert!(
            response.iter().any(|token| token == "respons"),
            "{response:?}"
        );
        assert!(response.iter().all(|token| token.len() > 1), "{response:?}");
        let broken = tokens("SHA-1");
        let joined = tokens("sha1");
        assert!(
            broken.contains(&"sha".to_string()) && joined.contains(&"sha".to_string()),
            "{broken:?} vs {joined:?}"
        );
        assert!(broken.contains(&"1".to_string()) && joined.contains(&"1".to_string()));
        let slash = tokens("HTTP/2");
        let digits = tokens("http2");
        assert!(
            slash.contains(&"http".to_string()) && digits.contains(&"http".to_string()),
            "{slash:?} vs {digits:?}"
        );
        let address = tokens("IPv6");
        assert!(address.iter().any(|token| token == "ipv6"), "{address:?}");
        assert!(address.iter().any(|token| token == "ipv"), "{address:?}");
    }

    /// Only the terms both sides carry count, and the pass depends on both
    /// sides ascending.
    #[test]
    fn shared_terms_are_the_only_ones_that_count() {
        let left = [(1u32, 0.5f32), (4, 2.0), (9, 1.0)];
        let right = [(2u32, 3.0f32), (4, 0.5), (9, 0.25)];
        // 4 and 9 are shared: 2.0*0.5 + 1.0*0.25.
        assert!((sparse_dot(&left, &right) - 1.25).abs() < 1e-9);
        // Nothing shared is nothing, not an error and not a default score.
        assert_eq!(sparse_dot(&left, &[(2u32, 1.0f32), (3, 1.0)]), 0.0);
        assert_eq!(sparse_dot(&[], &right), 0.0);
    }

    /// Every name the panel accepts dispatches to its own voter.
    #[test]
    fn a_named_fuse_runs_the_voter_it_names() {
        // `c` is second on both ballots with most of the score mass: a score
        // voter ranks it first, a rank voter cannot.
        let first = vec![scored("a", 10.0), scored("c", 9.9), scored("b", 1.0)];
        let second = vec![scored("b", 10.0), scored("c", 9.9), scored("a", 1.0)];
        let now = crate::clock::utcnow();

        let order = |name: &str| -> Vec<String> {
            let panel = crate::panel::Panel::named(name, "none", "off").expect("voter");
            merge_ballots(&[first.clone(), second.clone()], 3, &panel, &now)
                .iter()
                .map(|hit| hit["id"].as_str().unwrap_or("").to_string())
                .collect()
        };

        let borda = order("borda");
        assert_eq!(borda.first().map(String::as_str), Some("a"), "{borda:?}");

        // Each score fusion answers with its own ranking, not Borda's.
        for name in ["combsum", "combmnz"] {
            let ranked = order(name);
            assert_eq!(
                ranked.first().map(String::as_str),
                Some("c"),
                "{name}: {ranked:?}"
            );
            assert_ne!(ranked, borda, "{name} is still answering as borda");
        }

        // Every rank voter answers with what its own module answers.
        let lists = [first.clone(), second.clone()];
        let keys: Vec<Vec<String>> = lists.iter().map(|hits| ballot_keys(hits)).collect();
        let k = 3;
        let expected: Vec<(&str, Vec<String>)> = vec![
            ("rrf", crate::rrf::rrf_merge(&keys, RRF_K0)),
            ("dowdall", crate::dowdall::dowdall_merge(&keys, k)),
            ("kemeny", crate::kemeny::kemeny_merge(&keys, k)),
            ("schulze", crate::schulze::schulze_merge(&keys, k)),
            ("copeland", crate::copeland::copeland_merge(&keys, k)),
            ("tideman", crate::tideman::ranked_pairs_merge(&keys, k)),
        ];
        for (name, want) in expected {
            let want: Vec<String> = want
                .iter()
                .map(|key| key.rsplit('\u{0}').next().unwrap_or(key).to_string())
                .collect();
            assert_eq!(order(name), want, "{name} did not answer as its own module");
        }
    }

    /// Position stands in for a weight, so the diversify slot downstream sees a
    /// relevance that decreases with rank whichever voter produced the order.
    #[test]
    fn a_fused_weight_falls_with_position() {
        let ballots = vec![vec!["a".to_string(), "b".to_string(), "c".to_string()]];
        let scored_ballots = vec![vec![
            ("a".to_string(), 1.0),
            ("b".to_string(), 0.5),
            ("c".to_string(), 0.1),
        ]];
        let (ranked, weights) =
            fuse_scores(crate::panel::Fuse::Borda, &ballots, &scored_ballots, 3);
        assert_eq!(ranked, vec!["a", "b", "c"]);
        assert!(weights["a"] > weights["b"] && weights["b"] > weights["c"]);
    }

    /// One question, for the tests that only vary part of it.
    fn ask<'a>(
        user: &'a str,
        memory: &'a str,
        atoms: &'a [Record],
        query: &'a str,
        limit: usize,
        set: Option<&'a str>,
    ) -> Ask<'a> {
        Ask {
            user,
            memory,
            atoms,
            query,
            limit,
            set,
            kind: None,
            now: NOW,
        }
    }

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    fn atom(value: Value) -> Record {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn stopwords_leave_the_query() {
        assert_eq!(tokens("what is the parser"), vec!["parser".to_string()]);
        assert!(tokens("the and of").is_empty());
    }

    #[test]
    fn a_one_block_card_splits_on_lines() {
        // Otherwise a card of one-line claims scores as one paragraph and the
        // whole file comes back as a single hit.
        let lines = paragraphs("first claim\nsecond claim\nthird claim\n");
        assert_eq!(lines.len(), 3, "{lines:?}");
        let paras = paragraphs("first block\nstill first\n\nsecond block\n");
        assert_eq!(paras.len(), 2, "{paras:?}");
    }

    #[test]
    fn edit_distance_stops_counting_at_two() {
        assert_eq!(edits("abc", "abc"), 0);
        assert_eq!(edits("abc", "abd"), 1);
        assert_eq!(edits("abc", "abcd"), 1);
        assert_eq!(edits("abc", "xyz"), 3);
        assert_eq!(
            edits("a", "abcdef"),
            2,
            "a far pair is not measured exactly"
        );
    }

    #[test]
    fn a_short_query_is_exact_only() {
        // "pr" is not a prefix of "prefers", or every query matches everything.
        assert_eq!(token_score("pr", "prefers"), 0.0);
        assert_eq!(token_score("pr", "pr"), 4.0);
        let near = token_score("prefer", "prefers");
        let early = token_score("pref", "prefers");
        assert!(near > early, "{near} vs {early}");
        // A fresh prefix carries at most one point of recency. That point
        // must leave it under an exact word.
        assert!(near + 1.0 < token_score("prefers", "prefers"), "{near}");
        assert_eq!(token_score("efer", "prefers"), 2.0);
        assert!(near > token_score("efer", "prefers"), "{near}");
        assert_eq!(token_score("prefrs", "prefers"), 1.5, "one edit");
        let identifier = "scanxxxx_configuration_module_extra";
        let short = token_score("scan", identifier);
        assert!(
            short + 1.0 < token_score("scan", "scan"),
            "a four-letter prefix tied the word: {short}"
        );
    }

    #[test]
    fn recency_halves_over_the_half_life() {
        let two_weeks_ago = "2025-12-18T00:00:00.000Z";
        let weight = recency(Some(two_weeks_ago), NOW);
        assert!((weight - 0.5).abs() < 1e-9, "{weight}");
        assert_eq!(recency(None, NOW), 1.0);
        assert_eq!(recency(Some(""), NOW), 1.0);
        assert_eq!(
            recency(Some("not a stamp"), NOW),
            1.0,
            "unparsed is current"
        );
    }

    #[test]
    fn the_seat_card_outranks_the_workspace_card_at_equal_relevance() {
        let hits = search_linear(&ask(
            "prefer ripgrep",
            "prefer ripgrep",
            &[],
            "ripgrep",
            10,
            None,
        ));
        assert_eq!(hits[0]["field"], json!("user"), "{hits:?}");
        assert!(
            hits[0]["score"].as_f64().unwrap() > hits[1]["score"].as_f64().unwrap(),
            "{hits:?}"
        );
    }

    #[test]
    fn an_atom_matches_on_its_entities_as_well_as_its_text() {
        let atoms = vec![atom(json!({
            "id": "a", "text": "nothing in the prose", "kind": "voice",
            "entities": ["ripgrep"]
        }))];
        let hits = search_linear(&ask("", "", &atoms, "ripgrep", 10, None));
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0]["id"], json!("a"));
    }

    #[test]
    fn a_due_atom_with_no_overlap_is_on_the_clock_not_in_search() {
        let atoms = vec![atom(json!({
            "id": "a", "text": "utterly unrelated", "kind": "voice",
            "due_at": "2020-01-01T00:00:00.000Z"
        }))];
        assert!(
            search_linear(&ask("", "", &atoms, "ripgrep", 10, None)).is_empty(),
            "due is the clock, not a search hit"
        );
        assert_eq!(due_hits(&atoms, None, NOW).len(), 1);
    }

    #[test]
    fn an_expired_atom_is_not_searched() {
        let atoms = vec![atom(json!({
            "id": "a", "text": "ripgrep here", "kind": "voice",
            "valid_to": "2020-01-01T00:00:00.000Z"
        }))];
        assert!(search_linear(&ask("", "", &atoms, "ripgrep", 10, None)).is_empty());
    }

    #[test]
    fn a_closed_atom_is_found_when_the_ask_is_inside_its_window() {
        let atoms = vec![atom(json!({
            "id": "a", "text": "ripgrep here", "kind": "voice",
            "valid_from": "2023-01-01T00:00:00.000Z",
            "valid_to": "2024-12-01T00:00:00.000Z"
        }))];
        let then = Ask {
            now: "2024-06-01T00:00:00.000Z",
            ..ask("", "", &atoms, "ripgrep", 10, None)
        };
        let hits = search_linear(&then);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0]["id"], json!("a"));
        assert!(search_linear(&ask("", "", &atoms, "ripgrep", 10, None)).is_empty());
    }

    #[test]
    fn a_set_scope_filters_the_atoms_and_not_the_cards() {
        let atoms = vec![
            atom(json!({"id": "in", "text": "ripgrep", "kind": "voice", "set": "review"})),
            atom(json!({"id": "out", "text": "ripgrep", "kind": "voice"})),
        ];
        let hits = search_linear(&ask("", "", &atoms, "ripgrep", 10, Some("review")));
        let ids: Vec<&str> = hits.iter().filter_map(|h| h["id"].as_str()).collect();
        assert_eq!(ids, vec!["in"], "{hits:?}");
    }

    #[test]
    fn mail_is_searched_only_when_its_kind_is_named() {
        let letter =
            "msg 0123456789abcdef0123456789abcdef\nfrom inky\nto scratch\n\nripgrep the log";
        let atoms = vec![
            atom(json!({"id": "lesson", "text": "ripgrep the tree", "kind": "lesson"})),
            atom(json!({"id": "letter", "text": letter, "kind": "message"})),
        ];
        let plain = search_linear(&ask("", "", &atoms, "ripgrep", 10, None));
        let ids: Vec<&str> = plain.iter().filter_map(|h| h["id"].as_str()).collect();
        assert_eq!(ids, vec!["lesson"], "{plain:?}");
        let mut asked = ask("", "", &atoms, "ripgrep", 10, None);
        asked.kind = Some("message");
        let hits = search_linear(&asked);
        let ids: Vec<&str> = hits.iter().filter_map(|h| h["id"].as_str()).collect();
        assert_eq!(ids, vec!["letter"], "{hits:?}");
    }

    #[test]
    fn an_empty_query_finds_nothing_rather_than_everything() {
        let atoms = vec![atom(json!({"id": "a", "text": "x", "kind": "voice"}))];
        assert!(search_linear(&ask("u", "m", &atoms, "", 10, None)).is_empty());
        assert!(search_linear(&ask("u", "m", &atoms, "the and of", 10, None)).is_empty());
    }

    #[test]
    fn a_due_atom_with_no_query_overlap_is_not_a_search_hit() {
        // 212 due personas were filling every query at score 3.1. Due is
        // the clock (`due_hits`); search is overlap.
        let atoms = vec![atom(json!({
            "id": "persona-a",
            "kind": "persona",
            "text": "Apply Ask number strips and the two-lip close.",
            "due_at": "2020-01-01T00:00:00.000Z"
        }))];
        let hits = search_linear(&ask("", "", &atoms, "zzzzqqqq nonsense token", 10, None));
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn due_hits_lead_and_are_not_repeated_behind_themselves() {
        let atoms = vec![atom(json!({
            "id": "due", "text": "ripgrep", "kind": "voice",
            "due_at": "2020-01-01T00:00:00.000Z"
        }))];
        let due = due_hits(&atoms, None, NOW);
        let ranked = search_linear(&ask("", "", &atoms, "ripgrep", 10, None));
        assert_eq!(due.len(), 1);
        assert_eq!(ranked.len(), 1);
        let merged = front_due(due, ranked, 10);
        assert_eq!(merged.len(), 1, "one atom, one hit: {merged:?}");
    }

    #[test]
    fn a_due_set_bigger_than_the_window_still_leaves_room_for_relevance() {
        // 63 atoms were due against a limit of 10, so every query came back
        // with the same ten due rows at the same score and the ranked list
        // was computed and discarded.
        let due: Vec<Value> = (0..63)
            .map(|n| json!({"field": "atom", "id": format!("due-{n:02}"), "score": 3.1}))
            .collect();
        let ranked: Vec<Value> = (0..10)
            .map(|n| json!({"field": "atom", "id": format!("hit-{n:02}"), "score": 1.0}))
            .collect();
        let merged = front_due(due, ranked, 10);
        assert_eq!(merged.len(), 10);
        let ids: Vec<&str> = merged.iter().map(|h| h["id"].as_str().unwrap()).collect();
        assert_eq!(ids.iter().filter(|i| i.starts_with("due-")).count(), 5);
        assert_eq!(ids.iter().filter(|i| i.starts_with("hit-")).count(), 5);
        assert_eq!(ids[0], "due-00", "the review clock still leads");
    }

    #[test]
    fn due_takes_the_whole_window_when_nothing_ranked() {
        let due: Vec<Value> = (0..20)
            .map(|n| json!({"field": "atom", "id": format!("due-{n:02}"), "score": 3.1}))
            .collect();
        assert_eq!(front_due(due, vec![], 10).len(), 10);
    }

    #[test]
    fn a_short_ranked_list_lets_due_fill_the_rest() {
        let due: Vec<Value> = (0..8)
            .map(|n| json!({"field": "atom", "id": format!("due-{n:02}"), "score": 3.1}))
            .collect();
        let ranked = vec![json!({"field": "atom", "id": "hit-00", "score": 1.0})];
        let merged = front_due(due, ranked, 10);
        assert_eq!(merged.len(), 9, "{merged:?}");
    }

    #[test]
    fn a_zero_limit_answers_nothing() {
        let atoms = vec![atom(json!({"id": "a", "text": "ripgrep", "kind": "voice"}))];
        assert!(search_linear(&ask("", "", &atoms, "ripgrep", 0, None)).is_empty());
        assert!(front_due(vec![json!({})], vec![], 0).is_empty());
    }

    /// Twenty-four fresh lessons and one from January, all sharing the
    /// query words. The January lesson is held with twice the trust, a
    /// tenth of a point ahead of them; the half-life lifts the fresh ones by
    /// a whole point and puts them in the top k. Relevance mode leaves age
    /// out of the score and keeps the older lesson first. Without that
    /// tenth it ties them, and a tie goes to the newer write in either mode.
    #[test]
    fn relevance_keeps_an_older_lesson_the_half_life_cuts() {
        let now = "2026-10-22T00:00:00.000Z";
        let mut atoms = vec![atom(json!({
            "id": "a-january",
            "text": "zeta quorum kept january borda lesson intact here",
            "kind": "lesson",
            "trust": 2.0,
            "ts": "2025-01-15T00:00:00.000Z",
        }))];
        for i in 0..24 {
            atoms.push(atom(json!({
                "id": format!("f-{i:02}"),
                "text": format!("zeta quorum note{i:02} willow cedar maple birch pine"),
                "kind": "lesson",
                "trust": 1.0,
                "ts": now,
            })));
        }
        let asked = Ask {
            now,
            ..ask("", "", &atoms, "zeta quorum", 20, None)
        };
        let fused = search_linear_with_ranked(&asked, &[], Rank::Fused);
        let fused_ids = hit_ids(&fused);
        assert_eq!(fused_ids.len(), 20, "{fused_ids:?}");
        assert!(
            !fused_ids.contains(&"a-january"),
            "the half-life cut the january lesson: {fused_ids:?}"
        );
        let rel = search_linear_with_ranked(&asked, &[], Rank::Relevance);
        let rel_ids = hit_ids(&rel);
        assert_eq!(rel_ids.len(), 20, "{rel_ids:?}");
        assert_eq!(rel_ids[0], "a-january", "{rel_ids:?}");
    }

    /// The expansion learns its words from the first pass's best
    /// [`RM3_DOCS`]. Fourteen atoms tie on the question, so which of them it
    /// learns from must not depend on the order they were stored in.
    #[test]
    fn the_expansion_does_not_depend_on_the_order_atoms_were_stored_in() {
        let atoms: Vec<Record> = (0..14)
            .map(|n| {
                atom(json!({
                    "id": format!("atom-{n:02}"),
                    "kind": "lesson",
                    "text": format!("lease token mark{n:02}"),
                    "ts": NOW,
                }))
            })
            .collect();
        let expanded = |atoms: &[Record]| -> Vec<String> {
            let documents: Vec<Vec<String>> = atoms.iter().map(atom_tokens).collect();
            let index = crate::bm25::Index::build(documents.iter().map(Vec::as_slice));
            let asked = ask("", "", atoms, "lease token", atoms.len(), None);
            hit_ids(&search_bm25_expanded(&asked, &index, &documents))
                .into_iter()
                .map(str::to_string)
                .collect()
        };
        let stored = expanded(&atoms);
        assert_eq!(stored.len(), 14, "{stored:?}");
        let mut reversed = atoms.clone();
        reversed.reverse();
        assert_eq!(expanded(&reversed), stored);
    }

    fn hit_ids(hits: &[Value]) -> Vec<&str> {
        hits.iter().filter_map(|h| h["id"].as_str()).collect()
    }

    #[test]
    fn rank_parses_the_two_names_and_refuses_a_typo() {
        assert_eq!(Rank::parse(None).unwrap(), Rank::Fused);
        assert_eq!(Rank::parse(Some("")).unwrap(), Rank::Fused);
        assert_eq!(Rank::parse(Some("fused")).unwrap(), Rank::Fused);
        assert_eq!(Rank::parse(Some("Relevance")).unwrap(), Rank::Relevance);
        assert_eq!(
            Rank::parse(Some("nope")).unwrap_err(),
            "rank must be fused or relevance"
        );
    }
}

/// The identity of a hit across ranked lists: field and id, since a prose hit
/// has no id of its own.
#[must_use]
pub fn hit_key_of(hit: &Value) -> String {
    format!(
        "{}\u{0}{}",
        hit["field"].as_str().unwrap_or(""),
        hit["id"].as_str().unwrap_or("")
    )
}

/// Distinct keys of a ranked list, in order.
fn ballot_keys(hits: &[Value]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    hits.iter()
        .map(hit_key_of)
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

/// Reciprocal rank fusion's smoothing constant, as the paper sets it.
const RRF_K0: usize = 60;

/// Run the named voter; a key's weight is its position, since the voters
/// share no score scale. Ties keep first-seen order. Each ballot arrives
/// in [`Tie`] order, so hits tied on every ballot leave in it; an equal
/// vote between hits that different ballots ranked goes to the ballot
/// passed first.
fn fuse_scores(
    fuse: crate::panel::Fuse,
    ballots: &[Vec<String>],
    scored: &[crate::comb::ScoredBallot<String>],
    k: usize,
) -> (Vec<String>, std::collections::HashMap<String, f64>) {
    use crate::panel::Fuse;
    if ballots.is_empty() || k == 0 {
        return (Vec::new(), std::collections::HashMap::new());
    }
    let ranked = match fuse {
        Fuse::Borda => crate::borda::borda_merge(ballots, k),
        Fuse::Rrf => crate::rrf::rrf_merge(ballots, RRF_K0),
        // The two score fusions are the only voters that read the scores; every
        // other one reads position alone.
        Fuse::CombSum => crate::comb::combsum_merge(scored),
        Fuse::CombMnz => crate::comb::combmnz_merge(scored),
        Fuse::Dbsf => crate::comb::dbsf_merge(scored),
        Fuse::Convex => crate::comb::convex_merge(scored),
        Fuse::Dowdall => crate::dowdall::dowdall_merge(ballots, k),
        Fuse::Kemeny => crate::kemeny::kemeny_merge(ballots, k),
        Fuse::Schulze => crate::schulze::schulze_merge(ballots, k),
        Fuse::Copeland => crate::copeland::copeland_merge(ballots, k),
        Fuse::Tideman => crate::tideman::ranked_pairs_merge(ballots, k),
    };
    let n = ranked.len() as f64;
    let scores = ranked
        .iter()
        .enumerate()
        .map(|(index, key)| (key.clone(), n - index as f64))
        .collect();
    (ranked, scores)
}

/// One ballot as (key, score) pairs, which is what a score fusion needs.
fn scored_ballot(hits: &[Value]) -> crate::comb::ScoredBallot<String> {
    let mut seen = std::collections::HashSet::new();
    hits.iter()
        .filter_map(|hit| {
            let key = hit_key_of(hit);
            seen.insert(key.clone())
                .then(|| (key, hit["score"].as_f64().unwrap_or(0.0)))
        })
        .collect()
}

/// Named fuse, then diversify, then decay, over two ranked lists.
///
/// Not a de-duplicate: two lists that agree about a hit are two votes for it,
/// which is the whole reason to run a panel rather than concatenate.
#[must_use]
pub fn merge_ballots(
    ballots: &[Vec<Value>],
    limit: usize,
    panel: &crate::panel::Panel,
    now: &str,
) -> Vec<Value> {
    merge_ballots_ranked(ballots, limit, panel, now, Rank::Fused)
}

/// [`merge_ballots`] with the caller's rank. Relevance mode leaves the
/// panel's retrievability off: the fuse order is the relevance order,
/// and the cut at k is taken from that.
#[must_use]
pub fn merge_ballots_ranked(
    ballots: &[Vec<Value>],
    limit: usize,
    panel: &crate::panel::Panel,
    now: &str,
    rank: Rank,
) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let mut by_key: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    // Reversed, so an earlier list's copy of a hit is the one kept.
    for hits in ballots.iter().rev() {
        for hit in hits {
            by_key.insert(hit_key_of(hit), hit.clone());
        }
    }
    let keys: Vec<Vec<String>> = ballots.iter().map(|hits| ballot_keys(hits)).collect();
    let scored: Vec<crate::comb::ScoredBallot<String>> =
        ballots.iter().map(|hits| scored_ballot(hits)).collect();
    let (mut ranked, scores) = fuse_scores(panel.fuse, &keys, &scored, limit);
    let mut weights: std::collections::HashMap<String, f64> = ranked
        .iter()
        .map(|key| (key.clone(), scores.get(key).copied().unwrap_or(0.0)))
        .collect();

    // Relevance mode is the lexical, BM25 and cosine order. The
    // retrievability scale is what puts a fresh lookalike ahead of the
    // older lesson once both have made a ballot.
    if rank != Rank::Relevance && panel.decay != crate::panel::Decay::Off {
        let order: std::collections::HashMap<&String, usize> =
            ranked.iter().enumerate().map(|(i, k)| (k, i)).collect();
        for key in &ranked {
            let hit = &by_key[key];
            let source = hit["field"].as_str().unwrap_or("");
            // Since the last review when there was one, else since the write.
            let since = hit["review"]["last"]
                .as_str()
                .filter(|l| !l.is_empty())
                .or_else(|| hit["ts"].as_str());
            let age = since.map_or(0.0, |ts| clock::elapsed_days(ts, now));
            let stability = hit["review"]["stability"]
                .as_f64()
                .unwrap_or(crate::record::DEFAULT_STABILITY);
            if let Some(weight) = weights.get_mut(key) {
                *weight *= panel.decay_weight(source, age, stability);
            }
        }
        let mut sorted = ranked.clone();
        sorted
            .sort_by(|a, b| cmp_desc(weights[a], weights[b]).then_with(|| order[a].cmp(&order[b])));
        ranked = sorted;
    }

    let order = if panel.diversify == crate::panel::Diversify::None {
        ranked.clone()
    } else {
        let items: Vec<crate::mmr::Ranked> = ranked
            .iter()
            .map(|key| crate::mmr::Ranked {
                id: key.clone(),
                rel: weights[key],
                tokens: raw_tokens(by_key[key]["text"].as_str().unwrap_or("")),
            })
            .collect();
        panel.rerank(&items, 0.7)
    };
    // How many ballots named each hit, out of how many ran: two lists
    // agreeing is the panel's reason to exist, and a reader that wants
    // only what the ballots agree on can ask for `ballots >= 2`.
    let named: std::collections::HashMap<&String, usize> = keys
        .iter()
        .flat_map(|list| {
            list.iter()
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
        })
        .fold(std::collections::HashMap::new(), |mut m, k| {
            *m.entry(k).or_insert(0) += 1;
            m
        });
    let of = ballots.len();
    // The score a caller reads is the panel's, on one scale; the ballot's own
    // score stays beside it.
    order
        .into_iter()
        .filter_map(|key| {
            let mut hit = by_key.get(&key).cloned()?;
            if let Some(object) = hit.as_object_mut() {
                if let Some(own) = object.get("score").cloned() {
                    object.insert("ballot_score".into(), own);
                }
                object.insert("score".into(), json!(weights[&key]));
                object.insert(
                    "ballots".into(),
                    json!(named.get(&key).copied().unwrap_or(0)),
                );
                object.insert("of".into(), json!(of));
            }
            Some(hit)
        })
        .take(limit)
        .collect()
}

/// Higher finite weight first. Non-finite weights compare equal and sort
/// last, so a decay that overflows cannot panic the fuse.
fn cmp_desc(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_finite(), b.is_finite()) {
        (true, true) => b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal),
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => std::cmp::Ordering::Equal,
    }
}

/// Tokens with the stopwords kept, which is what a similarity wants.
///
/// Dropping them here would make two hits that share nothing but "the" look
/// alike to the diversifier.
fn raw_tokens(text: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for_each_span(text, |span| {
        let parts = identifier_parts(span);
        if parts.len() > 1 {
            out.insert(span.to_ascii_lowercase());
        }
        for part in parts {
            out.insert(part.to_ascii_lowercase());
        }
    });
    out
}

#[cfg(test)]
mod merge_tests {
    use super::*;
    use crate::panel::Panel;
    use serde_json::json;

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    fn hit(field: &str, id: &str, text: &str) -> Value {
        json!({"field": field, "id": id, "text": text, "score": 1.0})
    }

    fn default_panel() -> Panel {
        Panel::named("borda", "none", "off").unwrap()
    }

    #[test]
    fn a_hit_two_lists_agree_on_outranks_one_only_a_leader_named() {
        // Two votes beat one first place, which is the reason to run a panel
        // rather than concatenate the lists.
        let a = vec![hit("atom", "solo", "alpha"), hit("atom", "both", "beta")];
        let b = vec![hit("atom", "both", "beta"), hit("atom", "other", "gamma")];
        let merged = merge_ballots(&[a, b], 10, &default_panel(), NOW);
        assert_eq!(merged[0]["id"], json!("both"), "{merged:?}");
    }

    /// The score on a returned hit is the panel's fused weight, so two hits
    /// from different ballots read on one scale; the ballot's own score is
    /// kept beside it.
    #[test]
    fn a_hit_says_how_many_ballots_named_it() {
        let a = vec![hit("atom", "both", "alpha"), hit("atom", "solo", "beta")];
        let b = vec![hit("atom", "both", "alpha")];
        let merged = merge_ballots(&[a, b], 10, &default_panel(), NOW);
        let both = merged.iter().find(|h| h["id"] == "both").unwrap();
        let solo = merged.iter().find(|h| h["id"] == "solo").unwrap();
        assert_eq!(both["ballots"], json!(2));
        assert_eq!(solo["ballots"], json!(1));
        assert_eq!(both["of"], json!(2));
    }

    #[test]
    fn a_returned_score_is_the_panels() {
        let a = vec![hit("atom", "both", "alpha"), hit("atom", "solo", "beta")];
        let b = vec![hit("atom", "both", "alpha")];
        let merged = merge_ballots(&[a, b], 10, &default_panel(), NOW);
        let both = merged.iter().find(|h| h["id"] == "both").unwrap();
        let solo = merged.iter().find(|h| h["id"] == "solo").unwrap();
        assert!(both["score"].as_f64().unwrap() > solo["score"].as_f64().unwrap());
        assert!(both.get("ballot_score").is_some());
        let scores: Vec<f64> = merged
            .iter()
            .map(|h| h["score"].as_f64().unwrap())
            .collect();
        assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    }

    /// A claim reviewed long ago ranks below one reviewed today under the
    /// retrievability slot; off keeps the fused order.
    #[test]
    fn a_stale_claim_sinks_only_when_decay_reads_the_review_clock() {
        let hit = |id: &str, last: &str| {
            json!({
                "id": id, "field": "atoms", "text": "the same claim", "score": 1.0,
                "ts": "2026-01-01T00:00:00.000Z",
                "review": {"last": last, "stability": 1.0}
            })
        };
        let stale = hit("stale", "2025-10-01T00:00:00.000Z");
        let fresh = hit("fresh", NOW);
        let ballot = vec![stale, fresh];
        let off = merge_ballots(std::slice::from_ref(&ballot), 2, &default_panel(), NOW);
        assert_eq!(off[0]["id"], "stale");
        let fsrs = crate::panel::Panel::named("combmnz", "none", "fsrs").unwrap();
        let ranked = merge_ballots(std::slice::from_ref(&ballot), 2, &fsrs, NOW);
        assert_eq!(ranked[0]["id"], "fresh");
        assert_eq!(ranked.len(), 2);
        // The same ballot, with age left out of the cut. Retrievability
        // must not move the older claim behind the fresh one.
        let kept = merge_ballots_ranked(
            std::slice::from_ref(&ballot),
            2,
            &fsrs,
            NOW,
            Rank::Relevance,
        );
        assert_eq!(kept[0]["id"], "stale");
    }

    #[test]
    fn a_prose_hit_with_no_id_does_not_collapse_into_another() {
        let a = vec![hit("user", "", "one"), hit("memory", "", "two")];
        let merged = merge_ballots(&[a], 10, &default_panel(), NOW);
        assert_eq!(merged.len(), 2, "{merged:?}");
    }

    #[test]
    fn a_tie_keeps_the_order_it_was_first_seen_in() {
        // Otherwise two runs over the same data disagree.
        let a = vec![hit("atom", "x", "one"), hit("atom", "y", "two")];
        let b = vec![hit("atom", "y", "two"), hit("atom", "x", "one")];
        let first = merge_ballots(&[a.clone(), b.clone()], 10, &default_panel(), NOW);
        let second = merge_ballots(&[a, b], 10, &default_panel(), NOW);
        assert_eq!(first, second);
        assert_eq!(first[0]["id"], json!("x"), "{first:?}");
    }

    #[test]
    fn the_limit_is_applied_after_the_merge() {
        let a = vec![hit("atom", "a", "one"), hit("atom", "b", "two")];
        let b = vec![hit("atom", "c", "three")];
        assert_eq!(
            merge_ballots(&[a.clone(), b.clone()], 1, &default_panel(), NOW).len(),
            1
        );
        assert!(merge_ballots(&[a, b], 0, &default_panel(), NOW).is_empty());
    }

    #[test]
    fn an_empty_ballot_does_not_erase_the_other() {
        let a = vec![hit("atom", "a", "one")];
        let merged = merge_ballots(&[a, Vec::new()], 10, &default_panel(), NOW);
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn the_diversifier_reads_stopwords_too() {
        // "the" and "of" carry no query signal but they do say two texts look
        // alike, which is a different question.
        let with = raw_tokens("the parser of the header");
        assert!(with.contains("the"), "{with:?}");
        assert!(!tokens("the parser of the header").contains(&"the".to_string()));
    }
}
