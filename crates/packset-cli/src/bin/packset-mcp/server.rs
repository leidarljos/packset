//! The pack over MCP: a reader over the daemon, not a second store.
//! A writer that is down is reported as down, never as an empty pack.
//! A bad argument is a bad argument, and is not reported as a down writer.

use std::sync::Arc;

use packset_client::PacksetClient;
use rmcp::{
    handler::server::wrapper::Json, handler::server::wrapper::Parameters,
    handler::server::ServerHandler, model::*, prompt_handler, tool, tool_handler, tool_router,
    ErrorData as McpError,
};
use serde::Serialize;

use crate::args::*;

/// The most rows one tool call returns. A pack can hold more; the caller
/// asks again with a narrower question rather than pulling the pack into
/// the model's context.
const MAX_ROWS: usize = 32;
/// Claim text past this is cut. One long atom must not be the whole reply.
const MAX_TEXT_CHARS: usize = 2_000;
/// Accessions are short. The list is still finite.
const MAX_ACCESSIONS: usize = 256;
/// Serialized rows, so a burst of medium claims still fits one reply.
const MAX_OUTPUT_BYTES: usize = 48 * 1024;
/// Parallel reads against one writer. Past this, a call waits for a slot
/// instead of opening another blocking worker.
const MAX_IN_FLIGHT: usize = 8;

#[derive(Clone)]
pub struct PacksetServer {
    client: PacksetClient,
    workspace: String,
    /// `PACKSET_URL=off`. Reads fail closed. State reports the writer down.
    off: bool,
    slots: Arc<tokio::sync::Semaphore>,
}

/// One remembered claim.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AtomRow {
    /// The atom's id, when it has one.
    pub id: Option<String>,
    /// What the seat remembers.
    pub text: String,
    /// `conclusion`, `preference`, and the rest.
    pub kind: String,
    /// How well it matched, on the panel's scale.
    pub score: f64,
    /// The cross-encoder score. Null when this hit was not reranked.
    #[serde(default)]
    pub rerank_score: Option<f64>,
    /// Labels on the claim, `flag:credential-shaped` and the caller's own.
    /// Empty when the claim has none.
    pub labels: Vec<String>,
}

/// Labels on a stored atom. Empty when the record carries none.
fn atom_labels(atom: &serde_json::Value) -> Vec<String> {
    atom.get("labels")
        .and_then(serde_json::Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// What a pack is answering with, or why it is not.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct PackState {
    /// Whether the writer answered at all.
    pub up: bool,
    /// The workspace these answers are about.
    pub workspace: String,
    /// What the writer said about itself, when it is up.
    pub detail: Option<serde_json::Value>,
}

/// The writer did not answer. The message names the verb that starts one.
fn down(e: impl std::fmt::Display) -> McpError {
    McpError::internal_error(
        format!(
            "the pack writer did not answer: {e}. This is not an empty pack. \
             `packset ensure` starts one; until then nothing here can say what \
             the seat knows."
        ),
        None,
    )
}

fn not_empty(message: impl std::fmt::Display) -> String {
    format!("{message} This is not an empty pack.")
}

/// A client error keeps the writer's sentence. Only a writer that did not
/// answer is described as down. A 400 and a refused token are different
/// failures, and telling the caller to start a writer for either of them
/// starts a second one.
fn map_client_error(err: packset_client::Error) -> McpError {
    match err {
        packset_client::Error::Unavailable(message) => down(message),
        packset_client::Error::Refused(message) => {
            McpError::internal_error(not_empty(message), None)
        }
        packset_client::Error::Bad(message) if caller_rejected(&message) => {
            McpError::invalid_params(not_empty(message), None)
        }
        other => McpError::internal_error(not_empty(other), None),
    }
}

fn caller_rejected(message: &str) -> bool {
    message.contains(": 400:") || message.contains("must be") || message.contains(" required")
}

fn pack_off() -> McpError {
    McpError::internal_error(
        "PACKSET_URL=off: no pack on purpose. This is not an empty pack.",
        None,
    )
}

fn checked_as_of(raw: Option<&str>) -> Result<Option<String>, McpError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) if packset_core::clock::canonicalize(value).is_some() => {
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(McpError::invalid_params(
            not_empty("as_of must be a timestamp"),
            None,
        )),
    }
}

fn checked_rank(raw: Option<&str>) -> Result<Option<String>, McpError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => match packset_core::search::Rank::parse(Some(value)) {
            Ok(_) => Ok(Some(value.to_string())),
            Err(reason) => Err(McpError::invalid_params(not_empty(reason), None)),
        },
    }
}

fn checked_limit(raw: Option<u32>, default: u32) -> Result<u32, McpError> {
    match raw {
        None => Ok(default.min(MAX_ROWS as u32)),
        Some(0) => Err(McpError::invalid_params(
            not_empty("limit must be at least 1"),
            None,
        )),
        Some(n) => Ok(n.min(MAX_ROWS as u32)),
    }
}

fn cut_text(text: String) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        return text;
    }
    let mut out: String = text.chars().take(MAX_TEXT_CHARS).collect();
    out.push_str("...");
    out
}

/// Cap the row count, the claim text, and the serialized size together.
fn bound_rows(rows: Vec<AtomRow>, max: usize) -> Vec<AtomRow> {
    let max = max.min(MAX_ROWS);
    let mut out = Vec::new();
    let mut used = 2usize;
    for mut row in rows {
        row.text = cut_text(std::mem::take(&mut row.text));
        if row.labels.len() > 16 {
            row.labels.truncate(16);
        }
        let size = serde_json::to_string(&row)
            .map(|line| line.len())
            .unwrap_or(0);
        if out.len() == max
            || (!out.is_empty() && used.saturating_add(size).saturating_add(1) > MAX_OUTPUT_BYTES)
        {
            break;
        }
        used = used.saturating_add(size).saturating_add(1);
        out.push(row);
    }
    out
}

fn bound_accessions(names: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut used = 2usize;
    for name in names.into_iter().take(MAX_ACCESSIONS) {
        if !out.is_empty() && used.saturating_add(name.len()).saturating_add(3) > MAX_OUTPUT_BYTES {
            break;
        }
        used = used.saturating_add(name.len()).saturating_add(3);
        out.push(name);
    }
    out
}

fn row_from_hit(hit: packset_client::Hit) -> AtomRow {
    AtomRow {
        id: hit.id,
        text: hit.text,
        kind: hit.kind,
        score: hit.score,
        rerank_score: hit.rerank_score,
        labels: hit.labels,
    }
}

fn row_from_atom(atom: &serde_json::Value) -> AtomRow {
    AtomRow {
        id: atom
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        text: atom
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        kind: atom
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        score: 0.0,
        rerank_score: None,
        labels: atom_labels(atom),
    }
}

#[tool_router]
impl PacksetServer {
    /// Read the writer and workspace the seat uses, the same as `ljos doctor`.
    /// Loads `~/.config/ljos/env` when those keys are unset. `PACKSET_URL`
    /// wins over the port. An absent `PACKSET_WORKSPACE` is `seat`, not
    /// `default`. The client does not start a writer.
    #[must_use]
    pub fn from_env() -> Self {
        let workspace = packset_client::resolved_workspace();
        match PacksetClient::from_env() {
            Ok(client) => Self::ready(client.without_autostart(), workspace),
            Err(_) => Self {
                client: PacksetClient::new("http://127.0.0.1:0").without_autostart(),
                workspace,
                off: true,
                slots: Arc::new(tokio::sync::Semaphore::new(1)),
            },
        }
    }

    /// Open on a named port and workspace, for a test.
    #[cfg(test)]
    #[must_use]
    pub fn at(port: u16, workspace: impl Into<String>) -> Self {
        Self::at_limited(port, workspace, MAX_IN_FLIGHT)
    }

    #[cfg(test)]
    fn at_limited(port: u16, workspace: impl Into<String>, slots: usize) -> Self {
        Self::ready(
            PacksetClient::new(format!("http://127.0.0.1:{port}")).without_autostart(),
            workspace.into(),
        )
        .with_slots(slots)
    }

    #[cfg(test)]
    fn with_slots(mut self, slots: usize) -> Self {
        self.slots = Arc::new(tokio::sync::Semaphore::new(slots.max(1)));
        self
    }

    #[cfg(test)]
    fn writer_base(&self) -> &str {
        self.client.base()
    }

    fn ready(client: PacksetClient, workspace: String) -> Self {
        Self {
            client,
            workspace,
            off: false,
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT)),
        }
    }

    fn workspace_for(&self, given: Option<&str>) -> String {
        given
            .filter(|w| !w.is_empty())
            .unwrap_or(&self.workspace)
            .to_string()
    }

    /// One read. The slot is held until the worker finishes, so a burst of
    /// tool calls cannot pin a blocking thread per call. The client is the
    /// one this server opened: every call speaks to the same writer, and
    /// the HTTP pool under it keeps the sockets.
    async fn read<T, F>(&self, job: F) -> Result<T, McpError>
    where
        T: Send + 'static,
        F: FnOnce(&PacksetClient) -> Result<T, packset_client::Error> + Send + 'static,
    {
        if self.off {
            return Err(pack_off());
        }
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| McpError::internal_error(not_empty("the reader is stopping"), None))?;
        let client = self.client.clone();
        let joined = tokio::task::spawn_blocking(move || job(&client)).await;
        drop(permit);
        joined
            .map_err(|err| {
                McpError::internal_error(not_empty(format!("worker panicked: {err}")), None)
            })?
            .map_err(map_client_error)
    }

    #[tool(
        description = "What the seat remembers about a question, ranked by the panel the host configured. Pass rank=relevance to choose the top k by lexical, BM25 and cosine, with no half-life and no retrievability; omit rank for the shipped order. At most 32 hits are returned. An empty list means the pack holds nothing matching; a failure means the writer is not running or the argument was refused, which are different things.",
        annotations(
            title = "Search the pack",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn packset_search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<Json<Vec<AtomRow>>, McpError> {
        if args.query.trim().is_empty() {
            return Err(McpError::invalid_params(
                not_empty("a query with no words in it ranks the pack by nothing"),
                None,
            ));
        }
        let limit = checked_limit(args.limit, 10)?;
        let as_of = checked_as_of(args.as_of.as_deref())?;
        let rank = checked_rank(args.rank.as_deref())?;
        let workspace = self.workspace_for(args.workspace.as_deref());
        let query = args.query;
        let rerank = args.rerank.unwrap_or(false);
        let found = self
            .read(move |client| {
                client.search_ranked(
                    &workspace,
                    &query,
                    limit,
                    as_of.as_deref(),
                    rerank,
                    rank.as_deref(),
                )
            })
            .await?;
        Ok(Json(bound_rows(
            found.hits.into_iter().map(row_from_hit).collect(),
            limit as usize,
        )))
    }

    #[tool(
        description = "The atoms in a workspace, without their embedding vectors. Live-now when as_of is omitted; the ones that were live at that timestamp when it is set. At most 32 atoms are returned. Search cannot answer a dated question without this.",
        annotations(
            title = "Retrieve atoms, optionally as-of a date",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn packset_atoms(
        &self,
        Parameters(args): Parameters<AtomsArgs>,
    ) -> Result<Json<Vec<AtomRow>>, McpError> {
        let limit = checked_limit(args.limit, MAX_ROWS as u32)?;
        let as_of = checked_as_of(args.as_of.as_deref())?;
        let workspace = self.workspace_for(args.workspace.as_deref());
        let atoms = self
            .read(move |client| client.atoms_without_vectors(&workspace, as_of.as_deref()))
            .await?;
        Ok(Json(bound_rows(
            atoms.iter().map(row_from_atom).collect(),
            limit as usize,
        )))
    }

    #[tool(
        description = "Every deed accession the live atoms in a workspace cite, at most 256. This is the pack's half of the join: hand these to a deed store to find out what the remembered claims stand on.",
        annotations(
            title = "Accessions the pack cites",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn packset_accessions(
        &self,
        Parameters(args): Parameters<WorkspaceArgs>,
    ) -> Result<Json<Vec<String>>, McpError> {
        let workspace = self.workspace_for(args.workspace.as_deref());
        let res = self
            .read(move |client| client.accessions(&workspace))
            .await?;
        Ok(Json(bound_accessions(res)))
    }

    #[tool(
        description = "The remembered claims citing one deed accession, at most 32, which is the join walked the other way: from a product back to what the seat concluded from it.",
        annotations(
            title = "What cites a deed",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn packset_citers(
        &self,
        Parameters(args): Parameters<CitersArgs>,
    ) -> Result<Json<Vec<AtomRow>>, McpError> {
        let limit = checked_limit(args.limit, MAX_ROWS as u32)?;
        let workspace = self.workspace_for(args.workspace.as_deref());
        let accession = args.accession;
        let atoms = self
            .read(move |client| client.citers(&workspace, &accession))
            .await?;
        Ok(Json(bound_rows(
            atoms.iter().map(row_from_atom).collect(),
            limit as usize,
        )))
    }

    #[tool(
        description = "Whether the pack writer is running, and what it says about itself: counts by kind, the pinned set, and whether the search and dense projections are available. Ask this when another verb reports the writer down.",
        annotations(
            title = "Is the pack up",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn packset_state(
        &self,
        Parameters(args): Parameters<WorkspaceArgs>,
    ) -> Result<Json<PackState>, McpError> {
        let workspace = self.workspace_for(args.workspace.as_deref());
        if self.off {
            return Ok(Json(PackState {
                up: false,
                workspace,
                detail: None,
            }));
        }
        let permit = self.slots.clone().acquire_owned().await.ok();
        let client = self.client.clone();
        let ws_for_req = workspace.clone();
        // The one verb that answers when the writer is down.
        let status = tokio::task::spawn_blocking(move || client.status(Some(&ws_for_req))).await;
        drop(permit);
        match status {
            Ok(Ok(detail)) => Ok(Json(PackState {
                up: true,
                workspace,
                detail: Some(detail),
            })),
            _ => Ok(Json(PackState {
                up: false,
                workspace,
                detail: None,
            })),
        }
    }
}

#[tool_handler]
#[prompt_handler(router = Self::prompt_router())]
impl ServerHandler for PacksetServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new("packset", env!("CARGO_PKG_VERSION")))
        .with_instructions(
            "This reads a pack a local writer owns; it is not a store of its own. A \
                 failure here usually means the writer is not running, which is not an \
                 empty pack: ask whether the pack is up before concluding the seat knows \
                 nothing. A refused argument names itself and is not a down writer. The \
                 accession verbs are the join. What the seat remembers is in \
                 the atoms, what the work produced is in the deed store, and the accession \
                 is the only identifier that crosses.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Every tool reads; the daemon is the only writer.
    #[test]
    fn the_surface_only_reads() {
        let tools = PacksetServer::tool_router().list_all();
        assert!(tools.len() >= 4, "{} tools", tools.len());
        for tool in &tools {
            let hints = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{} carries no annotations", tool.name));
            assert_eq!(
                hints.read_only_hint,
                Some(true),
                "{} writes, and this surface has no business writing a pack",
                tool.name
            );
            assert_eq!(hints.open_world_hint, Some(false), "{}", tool.name);
        }
    }

    fn must_err<T>(result: Result<T, McpError>, what: &str) -> McpError {
        match result {
            Err(err) => err,
            Ok(_) => panic!("{what} succeeded"),
        }
    }

    /// A dead writer fails search and is reported by `state`.
    #[tokio::test]
    async fn a_writer_that_is_not_running_is_not_an_empty_pack() {
        // A port nothing listens on.
        let server = PacksetServer::at(1, "sample");

        let Err(err) = server
            .packset_search(Parameters(SearchArgs {
                query: "anything".into(),
                workspace: None,
                limit: None,
                as_of: None,
                rerank: None,
                rank: None,
            }))
            .await
        else {
            panic!("a dead writer answered a search");
        };
        let said = format!("{err:?}");
        assert!(said.contains("not an empty pack"), "{said}");
        assert!(said.contains("packset ensure"), "{said}");
        assert!(said.contains("did not answer"), "{said}");

        let state = server
            .packset_state(Parameters(WorkspaceArgs { workspace: None }))
            .await
            .expect("state answers even when the writer does not");
        assert!(!state.0.up);
        assert_eq!(state.0.workspace, "sample");
        assert!(state.0.detail.is_none());
    }

    /// An absent or empty workspace is the seat's own.
    #[test]
    fn a_missing_workspace_is_the_seats_own() {
        let server = PacksetServer::at(1, "sample");
        assert_eq!(server.workspace_for(None), "sample");
        assert_eq!(server.workspace_for(Some("")), "sample");
        assert_eq!(server.workspace_for(Some("other")), "other");
    }

    #[test]
    fn from_env_uses_ljos_env_workspace_not_default() {
        let dir = std::env::temp_dir().join(format!("packset-mcp-env-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".config/ljos")).unwrap();
        std::fs::write(
            dir.join(".config/ljos/env"),
            "PACKSET_WORKSPACE=git:example.com/seat/notes\nPACKSET_URL=http://127.0.0.1:9876\n",
        )
        .unwrap();
        let old_home = std::env::var("HOME").ok();
        let old_ws = std::env::var("PACKSET_WORKSPACE").ok();
        let old_url = std::env::var("PACKSET_URL").ok();
        let old_alias = std::env::var("INSIDE_MEMORY_URL").ok();
        unsafe {
            std::env::remove_var("PACKSET_WORKSPACE");
            std::env::remove_var("PACKSET_URL");
            std::env::remove_var("INSIDE_MEMORY_URL");
            std::env::set_var("HOME", &dir);
        }
        let server = PacksetServer::from_env();
        unsafe {
            match old_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match old_ws {
                Some(w) => std::env::set_var("PACKSET_WORKSPACE", w),
                None => std::env::remove_var("PACKSET_WORKSPACE"),
            }
            match old_url {
                Some(u) => std::env::set_var("PACKSET_URL", u),
                None => std::env::remove_var("PACKSET_URL"),
            }
            match old_alias {
                Some(u) => std::env::set_var("INSIDE_MEMORY_URL", u),
                None => std::env::remove_var("INSIDE_MEMORY_URL"),
            }
        }
        assert_eq!(server.workspace_for(None), "git:example.com/seat/notes");
        assert_ne!(server.workspace_for(None), "default");
        assert_eq!(server.writer_base(), "http://127.0.0.1:9876");
        assert!(!server.off);
    }

    #[test]
    fn rows_are_cut_by_count_text_and_bytes() {
        let long = "word ".repeat(MAX_TEXT_CHARS);
        let rows: Vec<AtomRow> = (0..100)
            .map(|i| AtomRow {
                id: Some(format!("id-{i}")),
                text: long.clone(),
                kind: "lesson".into(),
                score: 1.0,
                rerank_score: None,
                labels: vec!["flag:x".into(); 40],
            })
            .collect();
        let kept = bound_rows(rows, 100);
        assert!(kept.len() <= MAX_ROWS, "{}", kept.len());
        assert!(!kept.is_empty());
        assert!(kept[0].text.ends_with("..."), "{}", kept[0].text.len());
        assert!(kept[0].text.chars().count() <= MAX_TEXT_CHARS + 3);
        assert_eq!(kept[0].labels.len(), 16);
        let encoded = serde_json::to_string(&kept).unwrap();
        assert!(encoded.len() <= MAX_OUTPUT_BYTES + 64, "{}", encoded.len());
        let names: Vec<String> = (0..1_000).map(|i| format!("deed-note-{i}")).collect();
        let accessions = bound_accessions(names);
        assert!(accessions.len() <= MAX_ACCESSIONS);
        assert!(!accessions.is_empty());
    }

    #[tokio::test]
    async fn a_bad_argument_is_not_a_down_writer() {
        let server = PacksetServer::at(1, "sample");
        let started = Instant::now();
        let err = must_err(
            server
                .packset_search(Parameters(SearchArgs {
                    query: "fusion".into(),
                    workspace: None,
                    limit: None,
                    as_of: None,
                    rerank: None,
                    rank: Some("relevence".into()),
                }))
                .await,
            "a typo was searched",
        );
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        let said = format!("{err:?}");
        assert!(said.contains("fused or relevance"), "{said}");
        assert!(!said.contains("did not answer"), "{said}");
        assert!(said.contains("not an empty pack"), "{said}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a local check waited on a writer"
        );

        let empty = must_err(
            server
                .packset_search(Parameters(SearchArgs {
                    query: "   ".into(),
                    workspace: None,
                    limit: None,
                    as_of: None,
                    rerank: None,
                    rank: None,
                }))
                .await,
            "an empty query was searched",
        );
        assert_eq!(empty.code, ErrorCode::INVALID_PARAMS);

        let zero = must_err(
            server
                .packset_search(Parameters(SearchArgs {
                    query: "fusion".into(),
                    workspace: None,
                    limit: Some(0),
                    as_of: None,
                    rerank: None,
                    rank: None,
                }))
                .await,
            "limit 0 was sent",
        );
        assert_eq!(zero.code, ErrorCode::INVALID_PARAMS);
        let said = format!("{zero:?}");
        assert!(said.contains("at least 1"), "{said}");

        let dated = must_err(
            server
                .packset_atoms(Parameters(AtomsArgs {
                    workspace: None,
                    as_of: Some("tomorrow".into()),
                    limit: None,
                }))
                .await,
            "a bad timestamp was sent",
        );
        assert_eq!(dated.code, ErrorCode::INVALID_PARAMS);
        assert!(!format!("{dated:?}").contains("did not answer"));
    }

    struct Stub {
        port: u16,
        requests: Arc<Mutex<Vec<String>>>,
        max_in_flight: Arc<AtomicUsize>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Stub {
        fn spawn(expect: usize) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let max_in_flight = Arc::new(AtomicUsize::new(0));
            let recorded = Arc::clone(&requests);
            let inflight = Arc::clone(&max_in_flight);
            let current = Arc::new(AtomicUsize::new(0));
            let thread = std::thread::spawn(move || {
                // One thread per connection, so a slot bug shows up as two
                // reads in flight. A blocking accept would hide that.
                listener.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut handled = 0usize;
                while handled < expect && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            handled += 1;
                            let recorded = Arc::clone(&recorded);
                            let current = Arc::clone(&current);
                            let inflight = Arc::clone(&inflight);
                            std::thread::spawn(move || {
                                let mut stream = stream;
                                let req = read_request(&mut stream);
                                recorded.lock().unwrap().push(req.clone());
                                let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                                inflight.fetch_max(now, Ordering::SeqCst);
                                if req.contains("slow") {
                                    std::thread::sleep(Duration::from_millis(120));
                                }
                                let (status, body) = answer_for(&req);
                                respond(&mut stream, status, &body);
                                current.fetch_sub(1, Ordering::SeqCst);
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                requests,
                max_in_flight,
                thread,
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") || buf.len() > 8192 {
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn param(req: &str, key: &str) -> Option<String> {
        let line = req.lines().next()?;
        let query = line.split('?').nth(1)?.split(' ').next()?;
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=')?;
            if name == key {
                return Some(value.to_string());
            }
        }
        None
    }

    fn answer_for(req: &str) -> (&'static str, String) {
        if req.contains("q=bad") {
            return (
                "400 Bad Request",
                r#"{"error":"rank must be fused or relevance"}"#.into(),
            );
        }
        if req.contains("q=denied") {
            return ("401 Unauthorized", r#"{"error":"no"}"#.into());
        }
        if req
            .lines()
            .next()
            .is_some_and(|line| line.contains("GET /v1/atoms"))
        {
            return (
                "200 OK",
                r#"{"atoms":[{"id":"a","text":"kept","kind":"lesson","labels":["flag:x"],"embedding":[0.1]}]}"#
                    .into(),
            );
        }
        let text = param(req, "q").unwrap_or_else(|| "none".into());
        (
            "200 OK",
            format!(
                r#"{{"hits":[{{"id":"a","text":"{text}","kind":"lesson","score":1.0,"labels":[]}}]}}"#
            ),
        )
    }

    fn respond(stream: &mut TcpStream, status: &str, body: &str) {
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_high_limit_is_clamped_and_errors_keep_their_kind() {
        let stub = Stub::spawn(4);
        let server = PacksetServer::at(stub.port, "sample");
        let rows = server
            .packset_search(Parameters(SearchArgs {
                query: "fusion".into(),
                workspace: None,
                limit: Some(10_000),
                as_of: None,
                rerank: None,
                rank: None,
            }))
            .await
            .expect("search");
        assert_eq!(rows.0.len(), 1);
        assert_eq!(rows.0[0].text, "fusion");

        let bad = must_err(
            server
                .packset_search(Parameters(SearchArgs {
                    query: "bad".into(),
                    workspace: None,
                    limit: None,
                    as_of: None,
                    rerank: None,
                    rank: None,
                }))
                .await,
            "400",
        );
        assert_eq!(bad.code, ErrorCode::INVALID_PARAMS);
        let said = format!("{bad:?}");
        assert!(said.contains("400"), "{said}");
        assert!(!said.contains("did not answer"), "{said}");

        let denied = must_err(
            server
                .packset_search(Parameters(SearchArgs {
                    query: "denied".into(),
                    workspace: None,
                    limit: None,
                    as_of: None,
                    rerank: None,
                    rank: None,
                }))
                .await,
            "401",
        );
        let said = format!("{denied:?}");
        assert!(said.contains("401"), "{said}");
        assert!(!said.contains("did not answer"), "{said}");
        assert!(said.contains("not an empty pack"), "{said}");

        let atoms = server
            .packset_atoms(Parameters(AtomsArgs {
                workspace: None,
                as_of: None,
                limit: Some(5),
            }))
            .await
            .expect("atoms");
        assert_eq!(atoms.0.len(), 1);
        assert_eq!(atoms.0[0].labels, vec!["flag:x".to_string()]);
        assert!(!format!("{:?}", atoms.0).contains("embedding"));

        let _ = stub.thread.join();
        let lines = stub.requests.lock().unwrap().clone();
        let search = lines
            .iter()
            .find(|line| line.contains("GET /v1/search"))
            .unwrap();
        assert!(
            search.contains("limit=32"),
            "limit was not clamped: {search}"
        );
        let listing = lines
            .iter()
            .find(|line| line.contains("GET /v1/atoms"))
            .unwrap();
        assert!(
            listing.contains("embedding=omit"),
            "vectors were requested: {listing}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_slot_keeps_tool_calls_from_overlapping() {
        let stub = Stub::spawn(2);
        let server = PacksetServer::at_limited(stub.port, "sample", 1);
        let left = server.packset_search(Parameters(SearchArgs {
            query: "slow-a".into(),
            workspace: None,
            limit: None,
            as_of: None,
            rerank: None,
            rank: None,
        }));
        let right = server.packset_search(Parameters(SearchArgs {
            query: "slow-b".into(),
            workspace: None,
            limit: None,
            as_of: None,
            rerank: None,
            rank: None,
        }));
        let (left, right) = tokio::join!(left, right);
        assert_eq!(left.unwrap().0[0].text, "slow-a");
        assert_eq!(right.unwrap().0[0].text, "slow-b");
        let _ = stub.thread.join();
        assert_eq!(
            stub.max_in_flight.load(Ordering::SeqCst),
            1,
            "two reads ran at once"
        );
    }
}
