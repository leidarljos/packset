//! The accept and reject boundary, frozen.
//!
//! `goldens.json` is checked-in data rather than generated output: it fixes
//! which records the writer stores, which it refuses, and the exact words it
//! refuses them with, and the order a search gives equal scores. Read a diff
//! here as a change in what the daemon accepts or answers, not as a test
//! being updated to match the code.

use packset_core::search::{self, Ask, Rank, Record};
use serde_json::Value;

fn goldens() -> Value {
    let raw = include_str!("goldens.json");
    serde_json::from_str(raw).expect("goldens parse")
}

fn as_usize(v: &Value) -> usize {
    v.as_u64().expect("count") as usize
}

#[test]
fn prose_assessment_matches_the_corpus() {
    for case in goldens()["prose"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        let got = packset_core::prose::assess(text);
        assert_eq!(got.words, as_usize(&case["words"]), "words for {text:?}");
        assert_eq!(
            got.sentences,
            as_usize(&case["sentences"]),
            "sentences for {text:?}"
        );
        assert_eq!(
            got.adverbs,
            as_usize(&case["adverbs"]),
            "adverbs for {text:?}"
        );
        assert_eq!(
            got.passives,
            as_usize(&case["passives"]),
            "passives for {text:?}"
        );
        assert_eq!(
            got.hard_sentences,
            as_usize(&case["hard_sentences"]),
            "hard for {text:?}"
        );
        assert_eq!(
            got.very_hard_sentences,
            as_usize(&case["very_hard_sentences"]),
            "very hard for {text:?}"
        );
        match case["grade"].as_f64() {
            Some(want) => {
                let got = got.grade.unwrap_or_else(|| panic!("grade for {text:?}"));
                assert!(
                    (got - want).abs() < 1e-6,
                    "grade for {text:?}: {got} {want}"
                );
            }
            None => assert_eq!(got.grade, None, "grade for {text:?}"),
        }
        match case["ease"].as_f64() {
            Some(want) => {
                let got = got.ease.unwrap_or_else(|| panic!("ease for {text:?}"));
                assert!((got - want).abs() < 1e-6, "ease for {text:?}: {got} {want}");
            }
            None => assert_eq!(got.ease, None, "ease for {text:?}"),
        }
        let want_ratio = case["adverb_ratio"].as_f64().unwrap();
        assert!(
            (got.adverb_ratio - want_ratio).abs() < 1e-6,
            "adverb ratio for {text:?}"
        );
    }
}

#[test]
fn remote_normalization_matches_the_corpus() {
    for case in goldens()["remote"].as_array().unwrap() {
        let remote = case["remote"].as_str().unwrap();
        let got = packset_core::identity::normalize_remote(remote);
        match case["workspace"].as_str() {
            Some(want) => assert_eq!(got.as_deref(), Ok(want), "{remote}"),
            None => assert!(got.is_err(), "{remote} should not normalize"),
        }
    }
}

#[test]
fn workspace_slugs_match_the_corpus() {
    for case in goldens()["slug"].as_array().unwrap() {
        let workspace = case["workspace"].as_str().unwrap();
        let want = case["slug"].as_str().unwrap();
        assert_eq!(
            packset_core::identity::workspace_slug(workspace),
            want,
            "{workspace:?}"
        );
    }
}

#[test]
fn set_names_match_the_corpus() {
    for case in goldens()["set"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let got = packset_core::set_name::check(name);
        match case["set"].as_str() {
            Some(want) => assert_eq!(got.as_deref(), Ok(want), "{name:?}"),
            None => assert!(got.is_err(), "{name:?} should be refused"),
        }
    }
}

#[test]
fn atom_validation_matches_the_corpus() {
    for case in goldens()["atom"].as_array().unwrap() {
        let mut atom = case["input"].as_object().unwrap().clone();
        let shown = serde_json::to_string(&case["input"]).unwrap();
        let got = packset_core::record::validate(&mut atom);
        match case.get("error").and_then(Value::as_str) {
            Some(want) => {
                let err = got.unwrap_err();
                assert_eq!(err.0, want, "for {shown}");
            }
            None => {
                got.unwrap_or_else(|e| panic!("for {shown}: {e}"));
                let want = case["ok"].as_object().unwrap();
                // The normalized fields are the ones validate is responsible
                // for; the rest it must leave alone.
                for key in [
                    "kind",
                    "level",
                    "text",
                    "workspace",
                    "set",
                    "entities",
                    "labels",
                ] {
                    assert_eq!(atom.get(key), want.get(key), "{key} for {shown}");
                }
                assert!(atom.contains_key("prose"), "prose report for {shown}");
                assert_eq!(
                    atom.get("prose").and_then(|prose| prose.get("warning")),
                    want.get("prose").and_then(|prose| prose.get("warning")),
                    "prose.warning for {shown}"
                );
                assert_eq!(
                    atom.get("warnings"),
                    want.get("warnings"),
                    "warnings for {shown}"
                );
                assert_eq!(
                    atom.get("warning"),
                    want.get("warning"),
                    "warning for {shown}"
                );
            }
        }
    }
}

#[test]
fn entity_extraction_matches_the_corpus() {
    for case in goldens()["entities"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        let mut atom = serde_json::Map::new();
        atom.insert("text".into(), Value::String(text.to_string()));
        let got: Vec<String> = packset_core::record::entities_of(&atom)
            .into_iter()
            .collect();
        let want: Vec<String> = case["entities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(got, want, "entities for {text:?}");
    }
}

#[test]
fn review_scheduling_matches_the_corpus() {
    let all = goldens();
    let clock = all["review_clock"].as_str().unwrap();
    for case in all["review"].as_array().unwrap() {
        let mut atom = serde_json::Map::new();
        atom.insert("id".into(), Value::String("a".into()));
        let block = case["review_in"].as_object().unwrap();
        if !block.is_empty() {
            atom.insert("review".into(), case["review_in"].clone());
        }
        let grade = match case["grade"].as_str().unwrap() {
            "recalled" => packset_core::record::Grade::Recalled,
            "lapsed" => packset_core::record::Grade::Lapsed,
            _ => packset_core::record::Grade::Initial,
        };
        let interval = case["interval_s"].as_i64();
        packset_core::record::schedule_review(&mut atom, clock, grade, interval);

        let shown = serde_json::to_string(case).unwrap();
        assert_eq!(
            atom["due_at"].as_str(),
            case["due_at"].as_str(),
            "due_at for {shown}"
        );
        let want = case["review"].as_object().unwrap();
        let got = atom["review"].as_object().unwrap();
        for (key, wanted) in want {
            let mine = got.get(key).unwrap_or_else(|| panic!("{key} for {shown}"));
            match wanted.as_f64() {
                Some(w) if wanted.is_f64() => {
                    let m = mine.as_f64().unwrap();
                    assert!((m - w).abs() < 1e-9, "{key} for {shown}: {m} vs {w}");
                }
                _ => assert_eq!(mine, wanted, "{key} for {shown}"),
            }
        }
    }
}

#[test]
fn link_rewriting_matches_the_corpus() {
    let all = goldens();
    let case = &all["links"];
    let clock = case["clock"].as_str().unwrap();

    let live: Vec<serde_json::Map<String, Value>> = case["live"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();
    let mut subject = case["subject_in"].as_object().unwrap().clone();

    let rewritten = packset_core::record::apply_links(
        &mut subject,
        &live,
        packset_core::record::LINK_THRESHOLD,
        clock,
    );

    assert_eq!(
        subject["links"], case["subject_links"],
        "the subject's own links"
    );

    let mut got: Vec<(String, Value)> = rewritten
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), p["links"].clone()))
        .collect();
    got.sort_by(|a, b| a.0.cmp(&b.0));
    let want: Vec<(String, Value)> = case["rewritten"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), p["links"].clone()))
        .collect();
    assert_eq!(got, want, "the peers that changed");
}

#[test]
fn dropping_links_outside_the_live_set_matches_the_corpus() {
    let all = goldens();
    let want = all["links"]["filtered"].as_array().unwrap();
    let mut atoms: Vec<serde_json::Map<String, Value>> = vec![
        serde_json::from_str(r#"{"id":"a","links":["b","gone"]}"#).unwrap(),
        serde_json::from_str(r#"{"id":"b","links":["a"]}"#).unwrap(),
    ];
    packset_core::record::filter_live_links(&mut atoms);
    for (got, wanted) in atoms.iter().zip(want) {
        assert_eq!(got["links"], wanted["links"], "for {}", got["id"]);
    }
}

#[test]
fn tool_dump_detection_matches_the_corpus() {
    for case in goldens()["tool_dump"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        assert_eq!(
            packset_core::extract::is_tool_dump(text),
            case["is_dump"].as_bool().unwrap(),
            "for {text:?}"
        );
    }
}

#[test]
fn claim_extraction_matches_the_corpus() {
    for case in goldens()["claim"].as_array().unwrap() {
        let line = case["line"].as_str().unwrap();
        let got = packset_core::extract::claim_from_user(line);
        match case.get("kind").and_then(Value::as_str) {
            Some(kind) => {
                let (got_kind, got_claim) =
                    got.unwrap_or_else(|| panic!("expected a claim for {line:?}"));
                assert_eq!(got_kind, kind, "kind for {line:?}");
                assert_eq!(
                    got_claim,
                    case["claim"].as_str().unwrap(),
                    "claim for {line:?}"
                );
            }
            None => assert!(got.is_none(), "{line:?} should not be a claim"),
        }
    }
}

/// Every voter the panel answers to.
const FUSES: [&str; 9] = [
    "borda", "rrf", "combsum", "combmnz", "dowdall", "kemeny", "schulze", "copeland", "tideman",
];

/// Every rotation of `atoms` and of its reverse: each atom stored first,
/// last and in between, with no seed to report.
fn storage_orders(atoms: &[Record]) -> Vec<Vec<Record>> {
    let mut reversed = atoms.to_vec();
    reversed.reverse();
    let mut orders = Vec::new();
    for base in [atoms.to_vec(), reversed] {
        for shift in 0..base.len() {
            let mut turned = base.clone();
            turned.rotate_left(shift);
            orders.push(turned);
        }
    }
    orders
}

fn hit_ids(hits: &[Value]) -> Vec<&str> {
    hits.iter().filter_map(|hit| hit["id"].as_str()).collect()
}

/// Equal scores take one order on every path: the newer first write, then
/// the id. Each case is searched by the scan, BM25, the dense ballot and
/// every voter's fuse of the three, over its atoms in every storage order,
/// cut at every k.
#[test]
fn tie_order_matches_the_corpus() {
    let all = goldens();
    let ties = &all["ties"];
    let now = ties["now"].as_str().unwrap();
    let query = ties["query"].as_str().unwrap();
    let vector: Vec<f32> = ties["vector"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap() as f32)
        .collect();
    let atom = |id: &Value| -> Record {
        ties["atoms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == *id)
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("no atom {id}"))
            .clone()
    };
    for case in ties["cases"].as_array().unwrap() {
        let rank = Rank::parse(case["rank"].as_str()).unwrap();
        let want: Vec<&str> = case["order"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let atoms: Vec<Record> = case["atoms"].as_array().unwrap().iter().map(atom).collect();
        for stored in storage_orders(&atoms) {
            let shown: Vec<&str> = stored
                .iter()
                .filter_map(|a| a.get("id").and_then(Value::as_str))
                .collect();
            let documents: Vec<Vec<String>> = stored.iter().map(search::atom_tokens).collect();
            let index = packset_core::bm25::Index::build(documents.iter().map(Vec::as_slice));
            for k in 1..=stored.len() {
                let ask = Ask {
                    user: "",
                    memory: "",
                    atoms: &stored,
                    query,
                    limit: k,
                    set: None,
                    kind: None,
                    now,
                };
                let ballots = vec![
                    search::search_linear_with_ranked(&ask, &documents, rank),
                    search::search_bm25_ranked(&ask, &index, rank),
                    search::search_dense(&ask, &vector),
                ];
                for (path, hits) in ["scan", "bm25", "dense"].iter().zip(&ballots) {
                    assert_eq!(
                        hit_ids(hits),
                        want[..k],
                        "{path}, rank {}, k {k}, stored {shown:?}",
                        rank.as_str()
                    );
                }
                for fuse in FUSES {
                    let panel = packset_core::panel::Panel::parse(fuse, "mmr").unwrap();
                    let fused = search::merge_ballots_ranked(&ballots, k, &panel, now, rank);
                    assert_eq!(
                        hit_ids(&fused),
                        want[..k],
                        "{fuse}, rank {}, k {k}, stored {shown:?}",
                        rank.as_str()
                    );
                }
            }
        }
    }
}
