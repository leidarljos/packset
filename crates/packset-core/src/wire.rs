//! Binary Cap'n Proto wire codec for packset HTTP negotiation and
//! `packset-embed` child-process IPC.

use std::io::{BufRead, Cursor, Write};

use capnp::message::{Builder, ReaderOptions};
use capnp::serialize;
use serde_json::{Map, Value};

use crate::packset_capnp::{
    embed_request, embed_response, hit, http_envelope, http_request_body,
};

/// Media type used for Cap'n Proto HTTP request and response bodies.
pub const CAPNP_CONTENT_TYPE: &str = "application/x-capnp";

/// Whether an HTTP `Accept` or `Content-Type` header names Cap'n Proto.
#[must_use]
pub fn is_capnp_media(header: Option<&str>) -> bool {
    let Some(raw) = header else {
        return false;
    };
    raw.split(',').any(|part| {
        let media = part.split(';').next().unwrap_or("").trim();
        media.eq_ignore_ascii_case(CAPNP_CONTENT_TYPE)
            || media.eq_ignore_ascii_case("application/vnd.capnp")
    })
}

/// Encode a JSON request body into a Cap'n Proto `HttpRequestBody`.
///
/// # Errors
///
/// Returns an error if serialization fails.
pub fn encode_http_request_json(body: &Value) -> Result<Vec<u8>, String> {
    let raw = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let mut message = Builder::new_default();
    let mut root = message.init_root::<http_request_body::Builder<'_>>();
    root.set_json(&raw);
    let mut out = Vec::new();
    serialize::write_message(&mut out, &message).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Decode a Cap'n Proto `HttpRequestBody` into a JSON object map.
///
/// # Errors
///
/// Returns an error if the bytes are not a valid Cap'n Proto `HttpRequestBody`
/// or do not carry a JSON object.
pub fn decode_http_request_map(bytes: &[u8]) -> Result<Map<String, Value>, String> {
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    let mut cursor = Cursor::new(bytes);
    let reader = serialize::read_message(&mut cursor, ReaderOptions::new())
        .map_err(|e| format!("invalid capnp request body: {e}"))?;
    let root = reader
        .get_root::<http_request_body::Reader<'_>>()
        .map_err(|e| format!("invalid capnp request body: {e}"))?;
    let raw = root
        .get_json()
        .map_err(|e| format!("invalid capnp request body: {e}"))?
        .to_str()
        .map_err(|e| format!("invalid utf-8 in capnp request body: {e}"))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| "JSON object required".to_string())
}

const KNOWN_HIT_KEYS: &[&str] = &[
    "id",
    "text",
    "score",
    "kind",
    "ts",
    "entities",
    "ballots",
    "of",
    "rerank_score",
    "cosine",
    "dense_rank",
    "field",
    "origin",
    "due_at",
];

fn write_hit(mut dst: hit::Builder<'_>, value: &Value) -> Result<(), String> {
    let Some(obj) = value.as_object() else {
        dst.set_extra_json(&serde_json::to_string(value).map_err(|e| e.to_string())?);
        return Ok(());
    };
    if let Some(id) = obj.get("id").and_then(Value::as_str) {
        dst.set_has_id(true);
        dst.set_id(id);
    } else {
        dst.set_has_id(false);
    }
    dst.set_text(obj.get("text").and_then(Value::as_str).unwrap_or(""));
    dst.set_score(obj.get("score").and_then(Value::as_f64).unwrap_or(0.0));
    dst.set_kind(obj.get("kind").and_then(Value::as_str).unwrap_or(""));
    if let Some(ts) = obj.get("ts").and_then(Value::as_str) {
        dst.set_has_ts(true);
        dst.set_ts(ts);
    } else {
        dst.set_has_ts(false);
    }
    if let Some(entities) = obj.get("entities").and_then(Value::as_array) {
        let strs: Vec<&str> = entities.iter().filter_map(Value::as_str).collect();
        let mut list = dst.reborrow().init_entities(
            u32::try_from(strs.len()).map_err(|_| "entities list too large".to_string())?,
        );
        for (i, s) in strs.iter().enumerate() {
            list.set(i as u32, s);
        }
    }
    if let Some(ballots) = obj.get("ballots").and_then(Value::as_u64) {
        dst.set_has_ballots(true);
        dst.set_ballots(u32::try_from(ballots).unwrap_or(u32::MAX));
    } else {
        dst.set_has_ballots(false);
    }
    if let Some(of) = obj.get("of").and_then(Value::as_u64) {
        dst.set_has_of(true);
        dst.set_of(u32::try_from(of).unwrap_or(u32::MAX));
    } else {
        dst.set_has_of(false);
    }
    if let Some(rs) = obj.get("rerank_score").and_then(Value::as_f64) {
        dst.set_has_rerank_score(true);
        dst.set_rerank_score(rs);
    } else {
        dst.set_has_rerank_score(false);
    }
    if let Some(cos) = obj.get("cosine").and_then(Value::as_f64) {
        dst.set_has_cosine(true);
        dst.set_cosine(cos);
    } else {
        dst.set_has_cosine(false);
    }
    if let Some(rank) = obj.get("dense_rank").and_then(Value::as_u64) {
        dst.set_has_dense_rank(true);
        dst.set_dense_rank(u32::try_from(rank).unwrap_or(u32::MAX));
    } else {
        dst.set_has_dense_rank(false);
    }
    dst.set_field(obj.get("field").and_then(Value::as_str).unwrap_or(""));
    dst.set_origin(obj.get("origin").and_then(Value::as_str).unwrap_or(""));
    if let Some(due_at) = obj.get("due_at").and_then(Value::as_str) {
        dst.set_has_due_at(true);
        dst.set_due_at(due_at);
    } else {
        dst.set_has_due_at(false);
    }
    let mut extras = Map::new();
    for (k, v) in obj {
        if !KNOWN_HIT_KEYS.contains(&k.as_str()) {
            extras.insert(k.clone(), v.clone());
        }
    }
    if !extras.is_empty() {
        dst.set_extra_json(&serde_json::to_string(&Value::Object(extras)).map_err(|e| e.to_string())?);
    }
    Ok(())
}

fn read_hit(src: hit::Reader<'_>) -> Result<Value, String> {
    let mut map = Map::new();
    let field = src
        .get_field()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?;
    if !field.is_empty() {
        map.insert("field".into(), Value::String(field.to_string()));
    }
    if src.get_has_id() {
        let id = src
            .get_id()
            .map_err(|e| e.to_string())?
            .to_str()
            .map_err(|e| e.to_string())?;
        map.insert("id".into(), Value::String(id.to_string()));
    } else {
        map.insert("id".into(), Value::Null);
    }
    let kind = src
        .get_kind()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?;
    map.insert("kind".into(), Value::String(kind.to_string()));
    let text = src
        .get_text()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?;
    map.insert("text".into(), Value::String(text.to_string()));
    if src.get_has_ts() {
        let ts = src
            .get_ts()
            .map_err(|e| e.to_string())?
            .to_str()
            .map_err(|e| e.to_string())?;
        map.insert("ts".into(), Value::String(ts.to_string()));
    }
    if src.get_has_due_at() {
        let due_at = src
            .get_due_at()
            .map_err(|e| e.to_string())?
            .to_str()
            .map_err(|e| e.to_string())?;
        map.insert("due_at".into(), Value::String(due_at.to_string()));
    }
    let mut entities = Vec::new();
    for item in src.get_entities().map_err(|e| e.to_string())? {
        let s = item
            .map_err(|e| e.to_string())?
            .to_str()
            .map_err(|e| e.to_string())?;
        entities.push(Value::String(s.to_string()));
    }
    map.insert("entities".into(), Value::Array(entities));
    let origin = src
        .get_origin()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?;
    if !origin.is_empty() {
        map.insert("origin".into(), Value::String(origin.to_string()));
    }
    map.insert("score".into(), serde_json::json!(src.get_score()));
    if src.get_has_ballots() {
        map.insert("ballots".into(), serde_json::json!(src.get_ballots()));
    }
    if src.get_has_of() {
        map.insert("of".into(), serde_json::json!(src.get_of()));
    }
    if src.get_has_rerank_score() {
        map.insert(
            "rerank_score".into(),
            serde_json::json!(src.get_rerank_score()),
        );
    }
    if src.get_has_cosine() {
        map.insert("cosine".into(), serde_json::json!(src.get_cosine()));
    }
    if src.get_has_dense_rank() {
        map.insert("dense_rank".into(), serde_json::json!(src.get_dense_rank()));
    }
    let extra_raw = src
        .get_extra_json()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?;
    if !extra_raw.is_empty() {
        if let Ok(Value::Object(extras)) = serde_json::from_str::<Value>(extra_raw) {
            for (k, v) in extras {
                map.insert(k, v);
            }
        }
    }
    Ok(Value::Object(map))
}

/// Encode an HTTP answer into a Cap'n Proto `HttpEnvelope`, using typed
/// schemas for `/v1/search`, `/v1/accessions`, and error payloads.
///
/// # Errors
///
/// Returns an error if serialization fails.
pub fn encode_http_envelope(code: u16, path: &str, body: &Value) -> Result<Vec<u8>, String> {
    let mut message = Builder::new_default();
    let mut root = message.init_root::<http_envelope::Builder<'_>>();
    root.set_code(code);
    let mut body_builder = root.init_body();

    if code >= 400 {
        if let Some(obj) = body.as_object() {
            if obj.len() == 1 {
                if let Some(err) = obj.get("error").and_then(Value::as_str) {
                    body_builder.set_error(err);
                    let mut out = Vec::new();
                    serialize::write_message(&mut out, &message).map_err(|e| e.to_string())?;
                    return Ok(out);
                }
            }
        }
    }

    if code == 200 && path == "/v1/search" {
        if let Some(obj) = body.as_object() {
            if let Some(hits) = obj.get("hits").and_then(Value::as_array) {
                let mut search = body_builder.init_search();
                let mut extras = Map::new();
                for (k, v) in obj {
                    if k != "hits" {
                        extras.insert(k.clone(), v.clone());
                    }
                }
                if !extras.is_empty() {
                    search.set_extra_json(
                        &serde_json::to_string(&Value::Object(extras))
                            .map_err(|e| e.to_string())?,
                    );
                }
                let mut list = search.init_hits(
                    u32::try_from(hits.len()).map_err(|_| "hits list too large".to_string())?,
                );
                for (i, item) in hits.iter().enumerate() {
                    write_hit(list.reborrow().get(i as u32), item)?;
                }
                let mut out = Vec::new();
                serialize::write_message(&mut out, &message).map_err(|e| e.to_string())?;
                return Ok(out);
            }
        }
    }

    if code == 200 && path == "/v1/accessions" {
        if let Some(obj) = body.as_object() {
            if let (Some(ws), Some(accs)) = (
                obj.get("workspace").and_then(Value::as_str),
                obj.get("accessions").and_then(Value::as_array),
            ) {
                if obj.len() == 2 && accs.iter().all(Value::is_string) {
                    let mut acc = body_builder.init_accessions();
                    acc.set_workspace(ws);
                    let mut list = acc.init_accessions(
                        u32::try_from(accs.len())
                            .map_err(|_| "accessions list too large".to_string())?,
                    );
                    for (i, item) in accs.iter().enumerate() {
                        list.set(i as u32, item.as_str().unwrap_or(""));
                    }
                    let mut out = Vec::new();
                    serialize::write_message(&mut out, &message).map_err(|e| e.to_string())?;
                    return Ok(out);
                }
            }
        }
    }

    let raw = serde_json::to_string(body).map_err(|e| e.to_string())?;
    body_builder.set_json(&raw);
    let mut out = Vec::new();
    serialize::write_message(&mut out, &message).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Decode a Cap'n Proto `HttpEnvelope` back into `(status_code, json_body)`.
///
/// # Errors
///
/// Returns an error if the bytes are malformed.
pub fn decode_http_envelope(bytes: &[u8]) -> Result<(u16, Value), String> {
    let mut cursor = Cursor::new(bytes);
    let reader = serialize::read_message(&mut cursor, ReaderOptions::new())
        .map_err(|e| format!("invalid capnp response: {e}"))?;
    let root = reader
        .get_root::<http_envelope::Reader<'_>>()
        .map_err(|e| format!("invalid capnp response: {e}"))?;
    let code = root.get_code();
    let body = match root
        .get_body()
        .which()
        .map_err(|e| format!("invalid capnp envelope union: {e}"))?
    {
        http_envelope::body::Json(res) => {
            let raw = res
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?;
            serde_json::from_str(raw).map_err(|e| e.to_string())?
        }
        http_envelope::body::Error(res) => {
            let msg = res
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?;
            serde_json::json!({ "error": msg })
        }
        http_envelope::body::Accessions(res) => {
            let acc = res.map_err(|e| e.to_string())?;
            let ws = acc
                .get_workspace()
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?
                .to_string();
            let mut list = Vec::new();
            for item in acc.get_accessions().map_err(|e| e.to_string())? {
                let s = item
                    .map_err(|e| e.to_string())?
                    .to_str()
                    .map_err(|e| e.to_string())?;
                list.push(Value::String(s.to_string()));
            }
            serde_json::json!({ "workspace": ws, "accessions": list })
        }
        http_envelope::body::Search(res) => {
            let search = res.map_err(|e| e.to_string())?;
            let mut map = Map::new();
            let extra_raw = search
                .get_extra_json()
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?;
            if !extra_raw.is_empty() {
                if let Ok(Value::Object(extras)) = serde_json::from_str::<Value>(extra_raw) {
                    for (k, v) in extras {
                        map.insert(k, v);
                    }
                }
            }
            let mut hits = Vec::new();
            for item in search.get_hits().map_err(|e| e.to_string())? {
                hits.push(read_hit(item)?);
            }
            map.insert("hits".into(), Value::Array(hits));
            Value::Object(map)
        }
    };
    Ok((code, body))
}

/// Request sent to `packset-embed --capnp`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedReq {
    pub id: String,
    pub query: bool,
    pub payload: EmbedReqPayload,
}

/// Payload of an [`EmbedReq`].
#[derive(Debug, Clone, PartialEq)]
pub enum EmbedReqPayload {
    Single(String),
    Batch(Vec<String>),
    Rerank {
        question: String,
        candidates: Vec<String>,
    },
}

/// Response returned by `packset-embed --capnp`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedResp {
    pub id: String,
    pub payload: EmbedRespPayload,
}

/// Payload of an [`EmbedResp`].
#[derive(Debug, Clone, PartialEq)]
pub enum EmbedRespPayload {
    Vector(Vec<f32>),
    Vectors(Vec<Vec<f32>>),
    Scores(Vec<f32>),
    Sparse(Vec<(u32, f32)>),
    Late {
        tokens: Vec<Vec<f32>>,
        pooled: Vec<f32>,
        sparse: Vec<(u32, f32)>,
    },
    Error(String),
}

/// Write one binary Cap'n Proto `EmbedRequest` frame to `writer`.
///
/// # Errors
///
/// Returns an error if serialization or writing fails.
pub fn write_embed_request<W: Write>(mut writer: W, req: &EmbedReq) -> Result<(), String> {
    let mut message = Builder::new_default();
    let mut root = message.init_root::<embed_request::Builder<'_>>();
    root.set_id(&req.id);
    root.set_query(req.query);
    let mut payload = root.init_payload();
    match &req.payload {
        EmbedReqPayload::Single(text) => payload.set_single(text),
        EmbedReqPayload::Batch(texts) => {
            let mut list = payload.init_batch(
                u32::try_from(texts.len()).map_err(|_| "batch too large".to_string())?,
            );
            for (i, t) in texts.iter().enumerate() {
                list.set(i as u32, t);
            }
        }
        EmbedReqPayload::Rerank {
            question,
            candidates,
        } => {
            let mut r = payload.init_rerank();
            r.set_question(question);
            let mut list = r.init_candidates(
                u32::try_from(candidates.len()).map_err(|_| "candidates too large".to_string())?,
            );
            for (i, c) in candidates.iter().enumerate() {
                list.set(i as u32, c);
            }
        }
    }
    serialize::write_message(&mut writer, &message).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}

/// Read one binary Cap'n Proto `EmbedRequest` frame from `reader`, returning
/// `Ok(None)` cleanly on EOF.
///
/// # Errors
///
/// Returns an error if the frame is malformed.
pub fn read_embed_request<R: BufRead>(mut reader: R) -> Result<Option<EmbedReq>, String> {
    let Some(msg) = serialize::try_read_message(&mut reader, ReaderOptions::new())
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let root = msg
        .get_root::<embed_request::Reader<'_>>()
        .map_err(|e| e.to_string())?;
    let id = root
        .get_id()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?
        .to_string();
    let query = root.get_query();
    let payload = match root
        .get_payload()
        .which()
        .map_err(|e| e.to_string())?
    {
        embed_request::payload::Single(res) => {
            let text = res
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?
                .to_string();
            EmbedReqPayload::Single(text)
        }
        embed_request::payload::Batch(res) => {
            let mut texts = Vec::new();
            for item in res.map_err(|e| e.to_string())? {
                let s = item
                    .map_err(|e| e.to_string())?
                    .to_str()
                    .map_err(|e| e.to_string())?;
                texts.push(s.to_string());
            }
            EmbedReqPayload::Batch(texts)
        }
        embed_request::payload::Rerank(res) => {
            let r = res.map_err(|e| e.to_string())?;
            let question = r
                .get_question()
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?
                .to_string();
            let mut candidates = Vec::new();
            for item in r.get_candidates().map_err(|e| e.to_string())? {
                let s = item
                    .map_err(|e| e.to_string())?
                    .to_str()
                    .map_err(|e| e.to_string())?;
                candidates.push(s.to_string());
            }
            EmbedReqPayload::Rerank {
                question,
                candidates,
            }
        }
    };
    Ok(Some(EmbedReq { id, query, payload }))
}

/// Write one binary Cap'n Proto `EmbedResponse` frame to `writer`.
///
/// # Errors
///
/// Returns an error if serialization or writing fails.
pub fn write_embed_response<W: Write>(mut writer: W, resp: &EmbedResp) -> Result<(), String> {
    let mut message = Builder::new_default();
    let mut root = message.init_root::<embed_response::Builder<'_>>();
    root.set_id(&resp.id);
    let mut payload = root.init_payload();
    match &resp.payload {
        EmbedRespPayload::Vector(v) => {
            let mut list = payload.init_vector(
                u32::try_from(v.len()).map_err(|_| "vector too large".to_string())?,
            );
            for (i, &val) in v.iter().enumerate() {
                list.set(i as u32, val);
            }
        }
        EmbedRespPayload::Vectors(vs) => {
            let mut list = payload.init_vectors(
                u32::try_from(vs.len()).map_err(|_| "vectors list too large".to_string())?,
            );
            for (i, row) in vs.iter().enumerate() {
                let mut inner = list.reborrow().get(i as u32).init_values(
                    u32::try_from(row.len()).map_err(|_| "vector too large".to_string())?,
                );
                for (j, &val) in row.iter().enumerate() {
                    inner.set(j as u32, val);
                }
            }
        }
        EmbedRespPayload::Scores(s) => {
            let mut list = payload.init_scores(
                u32::try_from(s.len()).map_err(|_| "scores too large".to_string())?,
            );
            for (i, &val) in s.iter().enumerate() {
                list.set(i as u32, val);
            }
        }
        EmbedRespPayload::Sparse(pairs) => {
            let mut sp = payload.init_sparse();
            let n = u32::try_from(pairs.len()).map_err(|_| "sparse vector too large".to_string())?;
            let mut idxs = sp.reborrow().init_indices(n);
            for (i, (idx, _)) in pairs.iter().enumerate() {
                idxs.set(i as u32, *idx);
            }
            let mut wts = sp.init_weights(n);
            for (i, (_, w)) in pairs.iter().enumerate() {
                wts.set(i as u32, *w);
            }
        }
        EmbedRespPayload::Late {
            tokens,
            pooled,
            sparse,
        } => {
            let mut late = payload.init_late();
            {
                let mut tlist = late.reborrow().init_tokens(
                    u32::try_from(tokens.len()).map_err(|_| "tokens too large".to_string())?,
                );
                for (i, row) in tokens.iter().enumerate() {
                    let mut inner = tlist.reborrow().get(i as u32).init_values(
                        u32::try_from(row.len()).map_err(|_| "token vector too large".to_string())?,
                    );
                    for (j, &val) in row.iter().enumerate() {
                        inner.set(j as u32, val);
                    }
                }
            }
            {
                let mut plist = late.reborrow().init_pooled(
                    u32::try_from(pooled.len()).map_err(|_| "pooled vector too large".to_string())?,
                );
                for (i, &val) in pooled.iter().enumerate() {
                    plist.set(i as u32, val);
                }
            }
            {
                let mut sp = late.init_sparse();
                let n =
                    u32::try_from(sparse.len()).map_err(|_| "sparse vector too large".to_string())?;
                let mut idxs = sp.reborrow().init_indices(n);
                for (i, (idx, _)) in sparse.iter().enumerate() {
                    idxs.set(i as u32, *idx);
                }
                let mut wts = sp.init_weights(n);
                for (i, (_, w)) in sparse.iter().enumerate() {
                    wts.set(i as u32, *w);
                }
            }
        }
        EmbedRespPayload::Error(msg) => payload.set_error(msg),
    }
    serialize::write_message(&mut writer, &message).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}

/// Read one binary Cap'n Proto `EmbedResponse` frame from `reader`, returning
/// `Ok(None)` cleanly on EOF.
///
/// # Errors
///
/// Returns an error if the frame is malformed.
pub fn read_embed_response<R: BufRead>(mut reader: R) -> Result<Option<EmbedResp>, String> {
    let Some(msg) = serialize::try_read_message(&mut reader, ReaderOptions::new())
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let root = msg
        .get_root::<embed_response::Reader<'_>>()
        .map_err(|e| e.to_string())?;
    let id = root
        .get_id()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?
        .to_string();
    let payload = match root
        .get_payload()
        .which()
        .map_err(|e| e.to_string())?
    {
        embed_response::payload::Vector(res) => {
            let v = res.map_err(|e| e.to_string())?;
            EmbedRespPayload::Vector(v.iter().collect())
        }
        embed_response::payload::Vectors(res) => {
            let mut rows = Vec::new();
            for row in res.map_err(|e| e.to_string())? {
                let vals = row.get_values().map_err(|e| e.to_string())?;
                rows.push(vals.iter().collect());
            }
            EmbedRespPayload::Vectors(rows)
        }
        embed_response::payload::Scores(res) => {
            let s = res.map_err(|e| e.to_string())?;
            EmbedRespPayload::Scores(s.iter().collect())
        }
        embed_response::payload::Sparse(res) => {
            let sp = res.map_err(|e| e.to_string())?;
            let idxs = sp.get_indices().map_err(|e| e.to_string())?;
            let wts = sp.get_weights().map_err(|e| e.to_string())?;
            if idxs.len() != wts.len() {
                return Err("sparse indices and weights length mismatch".to_string());
            }
            let pairs: Vec<(u32, f32)> = idxs.iter().zip(wts.iter()).collect();
            EmbedRespPayload::Sparse(pairs)
        }
        embed_response::payload::Late(res) => {
            let late = res.map_err(|e| e.to_string())?;
            let mut tokens = Vec::new();
            for row in late.get_tokens().map_err(|e| e.to_string())? {
                let vals = row.get_values().map_err(|e| e.to_string())?;
                tokens.push(vals.iter().collect());
            }
            let pooled: Vec<f32> = late
                .get_pooled()
                .map_err(|e| e.to_string())?
                .iter()
                .collect();
            let sp = late.get_sparse().map_err(|e| e.to_string())?;
            let idxs = sp.get_indices().map_err(|e| e.to_string())?;
            let wts = sp.get_weights().map_err(|e| e.to_string())?;
            if idxs.len() != wts.len() {
                return Err("late sparse indices and weights length mismatch".to_string());
            }
            let sparse: Vec<(u32, f32)> = idxs.iter().zip(wts.iter()).collect();
            EmbedRespPayload::Late {
                tokens,
                pooled,
                sparse,
            }
        }
        embed_response::payload::Error(res) => {
            let msg = res
                .map_err(|e| e.to_string())?
                .to_str()
                .map_err(|e| e.to_string())?
                .to_string();
            EmbedRespPayload::Error(msg)
        }
    };
    Ok(Some(EmbedResp { id, payload }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn http_envelope_roundtrips_search_accessions_error_and_json() {
        let search = json!({
            "panel": "combmnz",
            "hits": [
                {
                    "field": "atom",
                    "id": "a1",
                    "kind": "lesson",
                    "text": "prefer capnp on internal wires",
                    "score": 0.92,
                    "ts": "2026-12-07T00:00:00.000Z",
                    "due_at": "2026-12-08T00:00:00.000Z",
                    "entities": ["seat:alpha", "deed-1"],
                    "origin": "human",
                    "ballots": 3,
                    "of": 3,
                    "rerank_score": 0.88,
                    "cosine": 0.77,
                    "dense_rank": 1,
                    "source": {"at": "2026-12-07T00:00:00.000Z"}
                }
            ]
        });
        let raw = encode_http_envelope(200, "/v1/search", &search).unwrap();
        let (code, got) = decode_http_envelope(&raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(got["panel"], "combmnz");
        assert_eq!(got["hits"][0]["id"], "a1");
        assert_eq!(got["hits"][0]["rerank_score"], 0.88);
        assert_eq!(got["hits"][0]["source"]["at"], "2026-12-07T00:00:00.000Z");

        let acc = json!({"workspace": "seat", "accessions": ["deed-a", "sha256:beef"]});
        let raw = encode_http_envelope(200, "/v1/accessions", &acc).unwrap();
        let (code, got) = decode_http_envelope(&raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(got, acc);

        let err = json!({"error": "workspace required"});
        let raw = encode_http_envelope(400, "/v1/pin", &err).unwrap();
        let (code, got) = decode_http_envelope(&raw).unwrap();
        assert_eq!(code, 400);
        assert_eq!(got, err);

        let pin = json!({"workspace": "seat", "set": "review"});
        let raw = encode_http_envelope(200, "/v1/pin", &pin).unwrap();
        let (code, got) = decode_http_envelope(&raw).unwrap();
        assert_eq!(code, 200);
        assert_eq!(got, pin);
    }

    #[test]
    fn http_request_body_roundtrips() {
        let body = json!({"workspace": "seat", "set": "ops"});
        let raw = encode_http_request_json(&body).unwrap();
        let decoded = decode_http_request_map(&raw).unwrap();
        assert_eq!(Value::Object(decoded), body);
    }

    #[test]
    fn embed_requests_and_responses_roundtrip_over_stream() {
        let mut req_buf = Vec::new();
        let reqs = vec![
            EmbedReq {
                id: "0".into(),
                query: true,
                payload: EmbedReqPayload::Single("hello".into()),
            },
            EmbedReq {
                id: "b".into(),
                query: false,
                payload: EmbedReqPayload::Batch(vec!["a".into(), "b".into()]),
            },
            EmbedReq {
                id: "q".into(),
                query: true,
                payload: EmbedReqPayload::Rerank {
                    question: "why".into(),
                    candidates: vec!["one".into(), "two".into()],
                },
            },
        ];
        for req in &reqs {
            write_embed_request(&mut req_buf, req).unwrap();
        }
        let mut cursor = Cursor::new(req_buf);
        let mut got_reqs = Vec::new();
        while let Some(req) = read_embed_request(&mut cursor).unwrap() {
            got_reqs.push(req);
        }
        assert_eq!(got_reqs, reqs);

        let mut resp_buf = Vec::new();
        let resps = vec![
            EmbedResp {
                id: "0".into(),
                payload: EmbedRespPayload::Vector(vec![0.25, -0.5]),
            },
            EmbedResp {
                id: "b".into(),
                payload: EmbedRespPayload::Vectors(vec![vec![1.0], vec![2.0, 3.0]]),
            },
            EmbedResp {
                id: "q".into(),
                payload: EmbedRespPayload::Scores(vec![0.9, 0.1]),
            },
            EmbedResp {
                id: "s".into(),
                payload: EmbedRespPayload::Sparse(vec![(3, 1.5), (42, 0.25)]),
            },
            EmbedResp {
                id: "l".into(),
                payload: EmbedRespPayload::Late {
                    tokens: vec![vec![0.1, 0.2]],
                    pooled: vec![0.3, 0.4],
                    sparse: vec![(7, 0.8)],
                },
            },
        ];
        for resp in &resps {
            write_embed_response(&mut resp_buf, resp).unwrap();
        }
        let mut cursor = Cursor::new(resp_buf);
        let mut got_resps = Vec::new();
        while let Some(resp) = read_embed_response(&mut cursor).unwrap() {
            got_resps.push(resp);
        }
        assert_eq!(got_resps, resps);
    }

    #[test]
    fn media_type_detection_matches_capnp() {
        assert!(is_capnp_media(Some("application/x-capnp")));
        assert!(is_capnp_media(Some(
            "application/x-capnp, application/json;q=0.9"
        )));
        assert!(is_capnp_media(Some("APPLICATION/X-CAPNP; charset=binary")));
        assert!(!is_capnp_media(Some("application/json")));
        assert!(!is_capnp_media(None));
    }
}
