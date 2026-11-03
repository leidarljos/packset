//! Mining an archived day into proposals a person can accept.
//!
//! Nothing here writes an atom.
//! A proposal is a review label with a verdict on it.
//! Accept hands the caller an atom to store.
//! This includes a verdict that is not `SUPPORTED`.
//! That verdict rides on the atom as a warning.

use std::collections::BTreeSet;
use std::path::PathBuf;

use packset_core::cheap::{self, CheapJob, CheapWhen};
use packset_core::{clock, extract};
use serde_json::{json, Map, Value};

use crate::cards;
use crate::home::Home;
use crate::store::Record;

/// Schema name for a proposal record.
pub const SCHEMA: &str = "inside.proposal/v1";
/// A claim shorter than this is not proposed. Eight characters is
/// "It works", the shortest sentence in this voice with a subject and a
/// verb. The miner takes the first sentence with its closing stop off, so
/// "yes", "done" and "short" fall under the floor and a two-word result
/// does not.
pub const MIN_CLAIM: usize = 8;

/// A cheap-model job is not allowed at this point in the cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheapError(pub String);

impl std::fmt::Display for CheapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheapError {}

/// Parse a job name, or say it is unknown.
fn parse_job(name: &str) -> Option<CheapJob> {
    match name {
        "extract" => Some(CheapJob::Extract),
        "fidelity" => Some(CheapJob::Fidelity),
        "linkRewrite" => Some(CheapJob::LinkRewrite),
        "dueSuggest" => Some(CheapJob::DueSuggest),
        _ => None,
    }
}

fn parse_when(name: &str) -> Option<CheapWhen> {
    match name {
        "compaction" => Some(CheapWhen::Compaction),
        "onDemand" => Some(CheapWhen::OnDemand),
        _ => None,
    }
}

/// Where one workspace's proposals are kept.
#[must_use]
pub fn proposals_path(home: &Home, workspace: &str) -> PathBuf {
    home.workspace_dir(workspace).join("proposals.jsonl")
}

/// The open proposals, last record per id winning.
///
/// The file is append-only, so accepting one leaves both records and the
/// later status is the answer. The history stays readable.
#[must_use]
pub fn list_open(home: &Home, workspace: &str) -> Vec<Value> {
    let path = proposals_path(home, workspace);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut seen: indexmap::IndexMap<String, Value> = indexmap::IndexMap::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = value.get("id").and_then(Value::as_str) else {
            continue;
        };
        seen.insert(id.to_string(), value);
    }
    seen.into_values()
        .filter(|rec| rec.get("status").and_then(Value::as_str) == Some("open"))
        .collect()
}

fn append(home: &Home, workspace: &str, rec: &Value) -> std::io::Result<()> {
    use std::io::Write;
    let path = proposals_path(home, workspace);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{}", serde_json::to_string(rec)?)
}

/// A claim reduced to what two spellings of it have in common.
#[must_use]
pub fn norm_claim(text: &str) -> String {
    text.to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', ',', ';', ':'])
        .to_string()
}

/// Everything already in the splice, which compaction must not re-capture.
///
/// Without this the miner proposes back what the cards and atoms already say,
/// once per day, forever.
#[must_use]
pub fn fence(home: &Home, workspace: &str, live: &[std::sync::Arc<Record>]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for path in [home.user_path(), home.memory_path(workspace)] {
        for part in entries(&cards::read_text(&path)) {
            let n = norm_claim(&part);
            if !n.is_empty() {
                out.insert(n);
            }
        }
    }
    for atom in live {
        let n = norm_claim(atom.get("text").and_then(Value::as_str).unwrap_or(""));
        if !n.is_empty() {
            out.insert(n);
        }
    }
    out
}

/// Paragraphs, the unit a card and an archive day are both lists of.
fn entries(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                let joined = current.join("\n").trim().to_string();
                if !joined.is_empty() {
                    out.push(joined);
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
            out.push(joined);
        }
    }
    out
}

/// Whether the fence already covers a claim, either way round.
#[must_use]
pub fn is_fenced(claim: &str, wall: &BTreeSet<String>) -> bool {
    let n = norm_claim(claim);
    if n.is_empty() {
        return false;
    }
    wall.iter()
        .any(|item| *item == n || n.contains(item.as_str()) || item.contains(n.as_str()))
}

/// Whether the transcript actually carries the claim.
///
/// Not evidence at all: it says the words were said, not that they were true.
/// Anything without a transcript is `NEI`.
/// Accept stores either verdict and labels one that is not `SUPPORTED`, so a claim nobody can point at still says so.
#[must_use]
pub fn fidelity_verdict(claim: &str, transcript: Option<&str>) -> &'static str {
    let n = norm_claim(claim);
    if n.is_empty() {
        return "NEI";
    }
    let source = norm_claim(transcript.unwrap_or(""));
    if !source.is_empty()
        && (source == n || source.contains(n.as_str()) || n.contains(source.as_str()))
    {
        "SUPPORTED"
    } else {
        "NEI"
    }
}

/// The text's first sentence, its closing punctuation off.
#[must_use]
pub fn first_sentence(text: &str) -> String {
    packset_core::prose::sentences(text)
        .into_iter()
        .next()
        .unwrap_or_else(|| text.to_string())
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';', ':'])
        .trim_end()
        .to_string()
}

/// What a proposal is being mined out of.
#[derive(Debug, Clone, Copy)]
pub struct Mining<'a> {
    /// The workspace the claim belongs to.
    pub workspace: &'a str,
    /// The cheap-model job asking.
    pub job: &'a str,
    /// Where in the cycle it is asking.
    pub when: &'a str,
    /// Everything already in the splice.
    pub wall: &'a BTreeSet<String>,
    /// What was actually said, if the caller has it.
    pub transcript: Option<&'a str>,
}

/// Propose one claim from one piece of text, or nothing.
///
/// # Errors
///
/// [`CheapError`] when the job or the point in the cycle is unknown.
pub fn propose(
    home: &Home,
    mining: Mining<'_>,
    text: &str,
    new_id: impl FnOnce() -> String,
) -> Result<Option<Value>, CheapError> {
    let Mining {
        workspace,
        job,
        when,
        wall,
        transcript,
    } = mining;
    // A known job off its point in the cycle still proposes.
    // The line on the proposal is the label.
    // An unknown job has no action to run.
    let off_cycle = match (parse_job(job), parse_when(when)) {
        (Some(j), Some(w)) => !cheap::allowed(j, w),
        _ => {
            return Err(CheapError(format!("{job} is not allowed on {when}")));
        }
    };
    let blob = text.trim();
    if blob.is_empty() || extract::is_tool_dump(blob) {
        return Ok(None);
    }
    let claim = first_sentence(blob);
    if claim.chars().count() < MIN_CLAIM {
        return Ok(None);
    }
    if is_fenced(&claim, wall) {
        return Ok(None);
    }
    let mut rec = json!({
        "schema": SCHEMA,
        "id": new_id(),
        "workspace": workspace,
        "text": claim,
        "job": job,
        "when": when,
        "status": "open",
        "ts": clock::utcnow(),
        "span": claim,
        "verdict": fidelity_verdict(&claim, transcript),
        "transcript": transcript.unwrap_or(""),
    });
    if off_cycle {
        rec.as_object_mut().unwrap().insert(
            "warning".into(),
            json!(format!("{job} is not allowed on {when}")),
        );
    }
    append(home, workspace, &rec).map_err(|e| CheapError(e.to_string()))?;
    Ok(Some(rec))
}

/// Mine one archived day into proposals.
///
/// # Errors
///
/// [`CheapError`] as [`propose`].
pub fn compact_day(
    home: &Home,
    workspace: &str,
    day: Option<&str>,
    live: &[std::sync::Arc<Record>],
    transcript: Option<&str>,
    mut new_id: impl FnMut() -> String,
) -> Result<Vec<Value>, CheapError> {
    let stamp = day.map_or_else(|| clock::utcnow()[..10].to_string(), str::to_string);
    let blob = cards::read_text(&home.archive_path(workspace, &stamp));
    let wall = fence(home, workspace, live);
    let mining = Mining {
        workspace,
        job: "extract",
        when: "compaction",
        wall: &wall,
        transcript,
    };
    let mut out = Vec::new();
    for part in entries(&blob) {
        if let Some(rec) = propose(home, mining, &part, &mut new_id)? {
            out.push(rec);
        }
    }
    Ok(out)
}

/// Whether an open proposal is this write again.
///
/// A retry of the same text, kind, origin and hook is the proposal already
/// held. It does not append another one.
fn same_hold(rec: &Value, atom: &Record) -> bool {
    let text = atom
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let norm = norm_claim(text);
    if norm.is_empty() || norm_claim(rec.get("text").and_then(Value::as_str).unwrap_or("")) != norm
    {
        return false;
    }
    if rec.get("origin").and_then(Value::as_str) != Some(packset_core::record::origin_of(atom)) {
        return false;
    }
    if rec.get("hook").and_then(Value::as_bool).unwrap_or(false)
        != packset_core::record::hook_of(atom)
    {
        return false;
    }
    match (
        rec.get("atom")
            .and_then(|body| body.get("kind"))
            .and_then(Value::as_str),
        atom.get("kind").and_then(Value::as_str),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

/// The last record for one proposal id. The file is append-only, so the
/// later status is the answer.
fn latest(home: &Home, workspace: &str, proposal_id: &str) -> Option<Value> {
    let raw = std::fs::read_to_string(proposals_path(home, workspace)).ok()?;
    let mut found = None;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("id").and_then(Value::as_str) == Some(proposal_id) {
            found = Some(value);
        }
    }
    found
}

/// The atom id an accepted proposal names, when that is its latest status.
#[must_use]
pub fn accepted_atom(home: &Home, workspace: &str, proposal_id: &str) -> Option<String> {
    let rec = latest(home, workspace, proposal_id)?;
    if rec.get("status").and_then(Value::as_str) != Some("accepted") {
        return None;
    }
    rec.get("atom_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// File a write that must not become a live atom.
///
/// An `agent-derived` lesson and a hook write land here. The atom is kept
/// on the proposal, so accept can store that lesson rather than a mined
/// one. The same write again returns the open proposal.
///
/// # Errors
///
/// The append's.
pub fn hold(
    home: &Home,
    workspace: &str,
    atom: &Record,
    why: &str,
    new_id: impl FnOnce() -> String,
) -> Result<Value, CheapError> {
    if let Some(existing) = list_open(home, workspace)
        .into_iter()
        .find(|rec| same_hold(rec, atom))
    {
        return Ok(existing);
    }
    let text = atom
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let origin = packset_core::record::origin_of(atom);
    let mut body = atom.clone();
    body.remove("embedding");
    let rec = json!({
        "schema": SCHEMA,
        "id": new_id(),
        "workspace": workspace,
        "text": text,
        "origin": origin,
        "hook": packset_core::record::hook_of(atom),
        "job": "admission",
        "when": "onDemand",
        "status": "open",
        "ts": clock::utcnow(),
        "span": text,
        "verdict": "SUPPORTED",
        "transcript": "",
        "why": why,
        "atom": body,
    });
    append(home, workspace, &rec).map_err(|e| CheapError(e.to_string()))?;
    Ok(rec)
}

/// The atom an accepted proposal becomes, unstored.
///
/// # Errors
///
/// [`CheapError`] when the id is not open.
/// A verdict other than `SUPPORTED` is a warning on the atom, and the atom is still returned.
pub fn accept(
    home: &Home,
    workspace: &str,
    proposal_id: &str,
) -> Result<(Record, Value), CheapError> {
    let open = list_open(home, workspace);
    let rec = open
        .into_iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(proposal_id))
        .ok_or_else(|| CheapError(format!("no open proposal {proposal_id}")))?;
    let verdict = rec.get("verdict").and_then(Value::as_str).unwrap_or("NEI");
    let flagged = verdict != "SUPPORTED";
    // An admission hold carries the atom that waited.
    // Accept stores that atom.
    // The origin rises, which is the record that the person accepted it.
    // Kind, level, entities, source and text stay.
    // The hook flag comes off, or the store would hold the write again.
    if let Some(stored) = rec.get("atom").and_then(Value::as_object) {
        let mut atom = stored.clone();
        atom.insert("origin".into(), json!(packset_core::atom::USER_DECLARED));
        atom.remove("hook");
        atom.remove("embedding");
        atom.insert("workspace".into(), json!(workspace));
        if flagged {
            packset_core::record::push_warning(&mut atom, format!("extractAccept: {verdict}"));
        }
        return Ok((atom, rec));
    }
    let text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let now = clock::utcnow();
    let mut atom = Map::new();
    atom.insert("schema".into(), json!(packset_core::record::SCHEMA));
    atom.insert("workspace".into(), json!(workspace));
    atom.insert("about_peer".into(), json!("user"));
    atom.insert("by_peer".into(), json!("extract"));
    atom.insert("kind".into(), json!("lesson"));
    // Derived, not explicit: nobody typed this, the miner found it, and a
    // reader deciding how much to trust it should be able to see that.
    atom.insert("level".into(), json!("derived"));
    // Accept is the rise to the user's origin. The proposal keeps whatever
    // origin it was filed with until this line.
    atom.insert("origin".into(), json!(packset_core::atom::USER_DECLARED));
    atom.insert("text".into(), json!(text.trim()));
    atom.insert("source".into(), Value::Null);
    atom.insert("ts".into(), json!(now));
    atom.insert("valid_from".into(), json!(now));
    atom.insert("valid_to".into(), Value::Null);
    atom.insert("due_at".into(), Value::Null);
    atom.insert("links".into(), json!([]));
    atom.insert("embedding".into(), Value::Null);
    atom.insert("trust".into(), json!(1.0));
    atom.insert("tombstone".into(), json!(false));
    if flagged {
        packset_core::record::push_warning(&mut atom, format!("extractAccept: {verdict}"));
    }
    Ok((atom, rec))
}

/// Record that a proposal was accepted, naming the atom it became.
///
/// # Errors
///
/// The append's.
pub fn mark_accepted(
    home: &Home,
    workspace: &str,
    proposal: &Value,
    atom_id: &str,
) -> Result<(), CheapError> {
    let mut rec = proposal.as_object().cloned().unwrap_or_default();
    rec.insert("status".into(), json!("accepted"));
    rec.insert("atom_id".into(), json!(atom_id));
    rec.insert("ts".into(), json!(clock::utcnow()));
    append(home, workspace, &Value::Object(rec)).map_err(|e| CheapError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, Home) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        (dir, home)
    }

    fn ids() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("p{n}")
        }
    }

    #[test]
    fn a_claim_normalizes_to_what_two_spellings_share() {
        assert_eq!(norm_claim("  Open  The Links.  "), "open the links");
        assert_eq!(norm_claim("Open the links;"), "open the links");
        assert_eq!(norm_claim(""), "");
    }

    #[test]
    fn extraction_off_compaction_is_proposed_with_a_warning() {
        let (_dir, home) = home();
        let wall = BTreeSet::new();
        let mining = Mining {
            workspace: "w",
            job: "extract",
            when: "onDemand",
            wall: &wall,
            transcript: Some("A claim worth keeping."),
        };
        let rec = propose(&home, mining, "A claim worth keeping.", || "p".into())
            .unwrap()
            .unwrap();
        assert_eq!(rec["warning"], json!("extract is not allowed on onDemand"));
        assert_eq!(rec["status"], json!("open"));
        // An unknown job has no action to run.
        let unknown = Mining {
            job: "whatever",
            when: "compaction",
            ..mining
        };
        let err = propose(&home, unknown, "A claim.", || "p".into()).unwrap_err();
        assert_eq!(err.0, "whatever is not allowed on compaction");
    }

    #[test]
    fn the_first_sentence_is_the_claim() {
        assert_eq!(first_sentence("One thing. Another."), "One thing");
        assert_eq!(first_sentence("No terminator here"), "No terminator here");
        assert_eq!(first_sentence("Trailing comma,"), "Trailing comma");
        assert_eq!(first_sentence("Ends with colon:"), "Ends with colon");
        assert_eq!(first_sentence("a . b"), "a");
        assert_eq!(first_sentence("Q? A."), "Q");
    }

    #[test]
    fn a_short_claim_or_a_tool_dump_proposes_nothing() {
        let (_dir, home) = home();
        let wall = BTreeSet::new();
        let mut next = ids();
        for text in ["short.", "  ", ""] {
            let got = propose(
                &home,
                Mining {
                    workspace: "w",
                    job: "extract",
                    when: "compaction",
                    wall: &wall,
                    transcript: None,
                },
                text,
                &mut next,
            )
            .unwrap();
            assert!(got.is_none(), "{text:?} proposed something");
        }
        let listing = "total 48\n".to_string()
            + &(0..7)
                .map(|i| format!("-rw-r--r-- 1 x x 0 Jan 1 00:00 f{i}"))
                .collect::<Vec<_>>()
                .join("\n");
        assert!(propose(
            &home,
            Mining {
                workspace: "w",
                job: "extract",
                when: "compaction",
                wall: &wall,
                transcript: None,
            },
            &listing,
            &mut next,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn the_fence_keeps_the_miner_from_re_proposing_the_splice() {
        let (_dir, home) = home();
        let mut wall = BTreeSet::new();
        wall.insert(norm_claim("Open review links after pushing"));
        let mut next = ids();
        assert!(propose(
            &home,
            Mining {
                workspace: "w",
                job: "extract",
                when: "compaction",
                wall: &wall,
                transcript: None,
            },
            "Open review links after pushing.",
            &mut next,
        )
        .unwrap()
        .is_none());
        // A different claim is not fenced.
        assert!(propose(
            &home,
            Mining {
                workspace: "w",
                job: "extract",
                when: "compaction",
                wall: &wall,
                transcript: None,
            },
            "Prefer ripgrep for search.",
            &mut next,
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn a_verdict_needs_the_transcript_to_carry_the_claim() {
        assert_eq!(
            fidelity_verdict("open the links", Some("please open the links now")),
            "SUPPORTED"
        );
        assert_eq!(
            fidelity_verdict("open the links", Some("something else")),
            "NEI"
        );
        assert_eq!(fidelity_verdict("open the links", None), "NEI");
        assert_eq!(fidelity_verdict("", Some("anything")), "NEI");
    }

    #[test]
    fn a_proposal_is_accepted_and_an_unsupported_verdict_is_labeled() {
        let (_dir, home) = home();
        let mut next = ids();
        let wall = BTreeSet::new();
        let bare = Mining {
            workspace: "w",
            job: "extract",
            when: "compaction",
            wall: &wall,
            transcript: None,
        };
        let nei = propose(&home, bare, "A claim with no transcript.", &mut next)
            .unwrap()
            .unwrap();
        assert_eq!(nei["verdict"], json!("NEI"));
        let (atom, _) = accept(&home, "w", nei["id"].as_str().unwrap()).unwrap();
        assert_eq!(atom["text"], json!("A claim with no transcript"));
        assert!(
            atom["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|line| line.as_str().unwrap_or("").contains("NEI")),
            "{atom:?}"
        );

        // The same claim with somebody able to point at it is acceptable.
        let witnessed = Mining {
            transcript: Some("A claim with a transcript."),
            ..bare
        };
        let supported = propose(&home, witnessed, "A claim with a transcript.", &mut next)
            .unwrap()
            .unwrap();
        assert_eq!(supported["verdict"], json!("SUPPORTED"));
        let (atom, _rec) = accept(&home, "w", supported["id"].as_str().unwrap()).unwrap();
        assert_eq!(atom["text"], json!("A claim with a transcript"));
        assert_eq!(atom["kind"], json!("lesson"));
        assert_eq!(
            atom["level"],
            json!("derived"),
            "nobody typed this and a reader should see that"
        );
        assert_eq!(atom["origin"], json!("user-declared"));
    }

    #[test]
    fn an_agent_derived_lesson_reaches_user_declared_only_through_accept() {
        let (_dir, home) = home();
        let mut next = ids();
        let lesson = json!({
            "text": "The fuse is CombMNZ.",
            "origin": "agent-derived",
            "kind": "lesson",
        })
        .as_object()
        .unwrap()
        .clone();
        let rec = hold(&home, "w", &lesson, "agent-derived", &mut next).unwrap();
        assert_eq!(rec["origin"], json!("agent-derived"));
        assert_eq!(rec["status"], json!("open"));
        assert!(packset_core::atom::launders(
            "agent-derived",
            "user-declared"
        ));
        let open = list_open(&home, "w");
        assert_eq!(open.len(), 1);
        let (atom, _) = accept(&home, "w", rec["id"].as_str().unwrap()).unwrap();
        assert_eq!(atom["origin"], json!("user-declared"));
    }

    #[test]
    fn a_held_atom_is_what_accept_writes_and_a_retry_is_the_same_proposal() {
        let (_dir, home) = home();
        let mut next = ids();
        let lesson = json!({
            "text": "The fuse is CombMNZ for this seat.",
            "origin": "agent-derived",
            "kind": "lesson",
            "level": "explicit",
            "entities": ["seat:inky", "issue:demo-amz9", "horizon:transient"],
            "source": {"via": "ljos", "harness": "inky"},
            "embedding": [0.1, 0.2],
        })
        .as_object()
        .unwrap()
        .clone();
        let first = hold(&home, "w", &lesson, "agent-derived", &mut next).unwrap();
        let again = hold(&home, "w", &lesson, "agent-derived", &mut next).unwrap();
        assert_eq!(first["id"], again["id"]);
        assert_eq!(list_open(&home, "w").len(), 1);
        assert!(
            first.get("embedding").is_none(),
            "the proposal stores no vector"
        );
        assert!(
            first["atom"].get("embedding").is_none(),
            "the held atom stores no vector"
        );
        let (atom, _) = accept(&home, "w", first["id"].as_str().unwrap()).unwrap();
        assert_eq!(atom["origin"], json!("user-declared"));
        assert_eq!(atom["kind"], json!("lesson"));
        assert_eq!(atom["level"], json!("explicit"));
        assert_eq!(atom["text"], json!("The fuse is CombMNZ for this seat."));
        assert_eq!(atom["source"]["via"], json!("ljos"));
        let tags = atom["entities"].as_array().unwrap();
        assert!(tags.iter().any(|t| t == "issue:demo-amz9"), "{tags:?}");
        assert!(atom.get("hook").is_none());
    }

    #[test]
    fn a_hook_write_is_filed_as_a_proposal() {
        let (_dir, home) = home();
        let mut next = ids();
        let lesson = json!({
            "text": "A correction the hook caught.",
            "hook": true,
        })
        .as_object()
        .unwrap()
        .clone();
        let rec = hold(&home, "w", &lesson, "hook", &mut next).unwrap();
        assert_eq!(rec["hook"], json!(true));
        assert_eq!(rec["origin"], json!("unknown"));
        assert_eq!(rec["why"], json!("hook"));
        assert_eq!(list_open(&home, "w").len(), 1);
    }

    #[test]
    fn accepting_closes_the_proposal_without_erasing_it() {
        let (_dir, home) = home();
        let mut next = ids();
        let wall = BTreeSet::new();
        let rec = propose(
            &home,
            Mining {
                workspace: "w",
                job: "extract",
                when: "compaction",
                wall: &wall,
                transcript: Some("A claim to accept."),
            },
            "A claim to accept.",
            &mut next,
        )
        .unwrap()
        .unwrap();
        let id = rec["id"].as_str().unwrap();
        assert_eq!(list_open(&home, "w").len(), 1);
        mark_accepted(&home, "w", &rec, "atom-1").unwrap();
        assert!(list_open(&home, "w").is_empty(), "no longer open");
        // The file is append-only, so the history is still readable.
        let raw = std::fs::read_to_string(proposals_path(&home, "w")).unwrap();
        assert_eq!(raw.lines().count(), 2, "{raw}");
        assert!(raw.contains("atom-1"));
        assert!(accept(&home, "w", id).is_err(), "twice is not open");
    }

    #[test]
    fn a_day_mines_each_paragraph_once() {
        let (_dir, home) = home();
        let day = "2026-01-01";
        let path = home.archive_path("w", day);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "The first claim worth keeping.\n\nThe second claim worth keeping.\n\nshort\n",
        )
        .unwrap();
        let got = compact_day(&home, "w", Some(day), &[], None, ids()).unwrap();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(list_open(&home, "w").len(), 2);
    }

    #[test]
    fn a_live_atom_fences_the_day_that_produced_it() {
        let (_dir, home) = home();
        let day = "2026-01-01";
        let path = home.archive_path("w", day);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "The first claim worth keeping.\n").unwrap();
        let live = vec![std::sync::Arc::new(
            serde_json::from_str::<Map<String, Value>>(
                r#"{"id":"a","text":"The first claim worth keeping."}"#,
            )
            .unwrap(),
        )];
        let got = compact_day(&home, "w", Some(day), &live, None, ids()).unwrap();
        assert!(got.is_empty(), "already remembered: {got:?}");
    }
}
