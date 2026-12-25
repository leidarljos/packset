//! The queue between the store and the search index.
//!
//! The index is a projection of the atoms, and another program writes it. A
//! write queues its change and returns. One run of that program applies a
//! burst when it pauses, or before the next read of the index: a run for
//! each write took most of the time of a fill of ten thousand claims.
//!
//! A run can take longer than an exit may. A writer that leaves writes down
//! what the index has not seen, and the next writer applies it.

use std::io::{self, Write as _};
use std::mem::discriminant;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::milli;

/// How long the projection waits after the last write before it is indexed.
/// A burst is indexed once when it pauses. 200 ms is longer than the gap
/// between two writes of one turn and shorter than the pause between turns.
/// A search does not wait this out: a read flushes first.
const DELAY: Duration = Duration::from_millis(200);
/// The longest a steady stream of writes keeps the index waiting. The
/// indexer is one process run per flush. On the default four workers, a
/// run every few seconds leaves the encoder its share; a run every write
/// did not. Three seconds is that bound.
const MAX_WAIT: Duration = Duration::from_secs(3);
/// Writes that end the wait early. A turn is a handful of atoms. 512 is
/// past any one turn, so a bulk import flushes in chunks instead of holding
/// the queue until [`MAX_WAIT`].
const BATCH: usize = 512;

/// One change the search index has yet to see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Change {
    /// Add or replace this document.
    Upsert(Value),
    /// Drop the document with this id.
    Delete(String),
}

#[derive(Debug, Default)]
struct Queue {
    /// In the order they were made.
    waiting: Vec<Change>,
    /// What the run in progress took. An exit does not wait for that run,
    /// so it writes these down as well.
    applying: Arc<Vec<Change>>,
    /// Whether a run is already on its way.
    scheduled: bool,
    /// Whether an exit has written the queue down. The file is then the
    /// next writer's, and a run that ends now leaves it.
    left: bool,
}

/// The changes one pack's index has yet to see, and the runs that apply
/// them.
#[derive(Debug)]
pub(crate) struct Projection {
    index: PathBuf,
    /// Where an exit writes the queue.
    file: PathBuf,
    /// Held to push, to take or to count, and never for a run.
    queue: Mutex<Queue>,
    /// Held for the length of a run, so two never apply out of order and a
    /// search waits for the one in progress. A write does not take it.
    running: Mutex<()>,
}

impl Projection {
    /// The queue for the index at `index`, with what the last writer left
    /// in `file` at its head.
    pub(crate) fn open(index: PathBuf, file: PathBuf) -> Self {
        let waiting = match std::fs::read_to_string(&file) {
            Ok(text) => text
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                eprintln!("packsetd: cannot read {}: {err}", file.display());
                Vec::new()
            }
        };
        Self {
            index,
            file,
            queue: Mutex::new(Queue {
                waiting,
                ..Queue::default()
            }),
            running: Mutex::new(()),
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `changes`. Without an indexer there is no index to keep level,
    /// and they are dropped.
    pub(crate) fn push(&self, changes: Vec<Change>) {
        if milli::binary().is_some() {
            self.queue().waiting.extend(changes);
        }
    }

    /// Start one run for what waits, unless one is on its way.
    pub(crate) fn schedule(self: &Arc<Self>) {
        {
            let mut queue = self.queue();
            if queue.scheduled || queue.waiting.is_empty() || milli::binary().is_none() {
                return;
            }
            queue.scheduled = true;
        }
        let run = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name("packsetd-project".to_string())
            .spawn(move || {
                run.wait_for_a_pause();
                run.queue().scheduled = false;
                run.flush();
            });
        if let Err(err) = started {
            eprintln!("packsetd: cannot start the search index's run: {err}");
            self.queue().scheduled = false;
        }
    }

    /// Return once no change arrived for [`DELAY`], or [`BATCH`] of them
    /// wait, or [`MAX_WAIT`] is over.
    fn wait_for_a_pause(&self) {
        let started = Instant::now();
        let mut seen = 0;
        loop {
            std::thread::sleep(DELAY);
            let waiting = self.queue().waiting.len();
            if waiting == seen || waiting >= BATCH || started.elapsed() >= MAX_WAIT {
                return;
            }
            seen = waiting;
        }
    }

    /// Bring the index level with every write so far, now. A read of the
    /// index calls this first, so a search sees its own writes.
    pub(crate) fn flush(&self) {
        if milli::binary().is_some() {
            self.flush_with(|changes| apply(changes, &self.index));
        }
    }

    fn flush_with(&self, apply: impl FnOnce(&[Change])) {
        let _running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let taken = {
            let mut queue = self.queue();
            if queue.waiting.is_empty() {
                return;
            }
            queue.applying = Arc::new(std::mem::take(&mut queue.waiting));
            Arc::clone(&queue.applying)
        };
        apply(&taken);
        let heavy = taken.len() >= BATCH;
        drop(taken);
        {
            let mut queue = self.queue();
            queue.applying = Arc::default();
            if !queue.left {
                // A writer's first run takes all that the last one left.
                let _ = std::fs::remove_file(&self.file);
            }
        }
        // A bulk import holds every document of the chunk. The copies are
        // gone; give the arenas back rather than keeping the high-water mark.
        if heavy {
            crate::store::release_heap();
        }
    }

    /// Write down what the index has not seen, for the next writer to
    /// apply. This is an exit's flush: it starts no program and waits for
    /// none.
    pub(crate) fn leave(&self) -> io::Result<()> {
        let mut queue = self.queue();
        queue.left = true;
        if queue.applying.is_empty() && queue.waiting.is_empty() {
            return Ok(());
        }
        let part = self.file.with_extension("part");
        let mut out = io::BufWriter::new(std::fs::File::create(&part)?);
        for change in queue.applying.iter().chain(&queue.waiting) {
            serde_json::to_writer(&mut out, change)?;
            out.write_all(b"\n")?;
        }
        out.flush()?;
        std::fs::rename(&part, &self.file)
    }
}

/// Apply `changes` to the index at `index` in order, neighbours of one kind
/// as one batch.
fn apply(changes: &[Change], index: &Path) {
    for batch in changes.chunk_by(|a, b| discriminant(a) == discriminant(b)) {
        let (mut docs, mut ids) = (Vec::new(), Vec::new());
        for change in batch {
            match change {
                Change::Upsert(doc) => docs.push(doc),
                Change::Delete(id) => ids.push(id),
            }
        }
        // One of the two is empty, and an empty batch starts nothing.
        let _ = milli::upsert(docs, index);
        let _ = milli::delete(ids, index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projection(home: &Path) -> Projection {
        Projection::open(home.join("index"), home.join("index.queue"))
    }

    fn add(name: &str) -> Change {
        Change::Upsert(serde_json::json!({"id": name}))
    }

    fn waiting(projection: &Projection) -> Vec<Change> {
        projection.queue().waiting.clone()
    }

    #[test]
    fn the_next_writer_gets_the_changes_in_order() {
        let home = tempfile::tempdir().unwrap();
        let changes = vec![add("a"), Change::Delete("a".into()), add("b")];
        let first = projection(home.path());
        first.queue().waiting.clone_from(&changes);
        first.leave().unwrap();
        assert_eq!(waiting(&projection(home.path())), changes);
    }

    #[test]
    fn a_run_in_progress_is_left_to_the_next_writer_too() {
        let home = tempfile::tempdir().unwrap();
        let first = projection(home.path());
        first.queue().waiting.push(add("taken"));
        first.flush_with(|taken| {
            assert_eq!(taken, [add("taken")]);
            first.queue().waiting.push(add("later"));
            first.leave().unwrap();
        });
        // The run ended after the exit wrote the file, and left it alone.
        assert_eq!(
            waiting(&projection(home.path())),
            [add("taken"), add("later")]
        );
    }

    #[test]
    fn the_file_goes_once_its_changes_are_applied() {
        let home = tempfile::tempdir().unwrap();
        let first = projection(home.path());
        first.queue().waiting.push(add("a"));
        first.leave().unwrap();
        let next = projection(home.path());
        assert!(next.file.exists(), "the file went before a run applied it");
        next.flush_with(|taken| assert_eq!(taken, [add("a")]));
        assert!(!next.file.exists(), "the file outlived its run");
        assert_eq!(waiting(&projection(home.path())), []);
    }

    #[test]
    fn an_exit_with_nothing_queued_writes_no_file() {
        let home = tempfile::tempdir().unwrap();
        let first = projection(home.path());
        first.leave().unwrap();
        assert!(!first.file.exists());
    }

    #[test]
    fn a_torn_line_costs_only_itself() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("index.queue"),
            "{\"delete\":\"a\"}\n{\"upsert\":{\"id\":\n{\"delete\":\"b\"}\n",
        )
        .unwrap();
        assert_eq!(
            waiting(&projection(home.path())),
            [Change::Delete("a".into()), Change::Delete("b".into())]
        );
    }
}
