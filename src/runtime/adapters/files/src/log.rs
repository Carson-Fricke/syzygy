//! The log as one JSON Lines file per conversation.
//!
//! A writer enters the gate, appends lines to each conversation's file, syncs
//! them, then adds one line to the index. Readers go by the index alone, so
//! they see an append only once all of it is on disk. Inside the gate only
//! one append happens at a time, across every process.
//!
//! Before writing, the writer notes in the gate's file which conversations it
//! writes. If it dies, the next process inside finds the note and settles
//! them first.

mod bodies;
mod index;
mod record;
mod recovery;

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use syzygy_runtime_storage::{
    Appended, Changed, Entry, Feeds, Found, Hold, Log, LogError, Plan, Query, Revision,
    Subscription, Watch, Write, combine, create_projection, plan, read_projection, validate,
};

use crate::{
    existing, failed,
    gate::{Entered, Gate},
    holds::Holds,
    open::{OpenFiles, write_at},
    paths::Paths,
    sync_directory,
};
use bodies::{Loaded, Wanted};
use index::{Change, Index};
use record::Row;
use recovery::{Key, Scope};

const INDEX: &str = "index.jsonl";
/// The layout this version reads and writes.
const FORMAT: &str = "1";
/// How often a watch looks for other processes' appends.
const POLL: Duration = Duration::from_millis(10);

#[derive(Clone)]
pub struct FileLog(Arc<Inner>);

struct Inner {
    paths: Paths,
    gate: Gate,
    /// Locked after the gate, never before it.
    index: Mutex<Index>,
    files: OpenFiles,
    feeds: Feeds,
    holds: Arc<Holds>,
}

/// Lines ready to append to one conversation's file.
struct Lines {
    path: PathBuf,
    at: u64,
    text: Vec<u8>,
}

impl FileLog {
    /// Open the store in `root`, creating it if needed, and settle what a
    /// crash left. Files of the workspace `home` sit directly in `root`, and
    /// every other workspace has a folder. The disk must be local.
    pub fn open(root: impl AsRef<Path>, home: &str) -> Result<Self, LogError> {
        let paths = Paths::new(root.as_ref(), home);
        let private = paths.private("");
        syzygy_local_home::ensure_private(paths.root())
            .and_then(|()| fs::create_dir_all(&private))
            .map_err(|error| failed(paths.root(), &error))?;
        let gate = Gate::open(paths.private("write.lock"))?;
        let entered = gate.enter()?;
        check_format(&paths.private("format"))?;
        let path = paths.private(INDEX);
        let index = Index::open(&path).map_err(|error| failed(&path, &error))?;
        drop(entered);
        let inner = Inner {
            holds: Arc::new(Holds::open(paths.private("locks"))?),
            paths,
            gate,
            index: Mutex::new(index),
            files: OpenFiles::default(),
            feeds: Feeds::default(),
        };
        drop(inner.enter_and_settle(Some(Scope::All))?);
        Ok(Self(Arc::new(inner)))
    }
}

fn check_format(path: &Path) -> Result<(), LogError> {
    let found = read_projection(path)
        .map_err(|error| LogError::Store(format!("{}: {error:?}", path.display()).into()))?;
    match found {
        None => {
            create_projection(path, FORMAT.as_bytes()).map_err(|error| failed(path, &error))?;
        }
        Some(found) if found == FORMAT.as_bytes() => {}
        Some(_) => {
            return Err(LogError::Store(
                format!(
                    "{} names another storage format. Open this store with the version that wrote it.",
                    path.display()
                )
                .into(),
            ));
        }
    }
    Ok(())
}

impl Inner {
    fn index(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tell this process's watches, and close the files of conversations
    /// that ended.
    fn announce(&self, index: &Index, changed: &[Changed]) {
        for change in changed {
            let (workspace, conversation) = (&change.workspace, &change.conversation);
            if index.conversation(workspace, conversation).is_none() {
                let path = self.paths.conversation(workspace, conversation);
                self.files.forget(&path);
            }
        }
        self.feeds.announce(changed);
    }

    fn index_failed(&self, error: &io::Error) -> LogError {
        failed(&self.paths.private(INDEX), error)
    }

    /// The index with every append recorded so far.
    fn current(&self) -> Result<MutexGuard<'_, Index>, LogError> {
        let mut index = self.index();
        let changed = index
            .catch_up()
            .map_err(|error| self.index_failed(&error))?;
        if let Some(changed) = changed {
            self.announce(&index, &changed);
            if !index.is_empty() {
                return Ok(index);
            }
        }
        // Damaged or gone. Only a writer may repair it.
        drop(index);
        self.enter().map(|(_, index)| index)
    }

    /// Become the only writer, with the index current and nothing left over
    /// from a writer that died.
    fn enter(&self) -> Result<(Entered<'_>, MutexGuard<'_, Index>), LogError> {
        self.enter_and_settle(None)
    }

    /// As `enter`, settling at least `scope`.
    fn enter_and_settle(
        &self,
        mut scope: Option<Scope>,
    ) -> Result<(Entered<'_>, MutexGuard<'_, Index>), LogError> {
        let mut gate = self.gate.enter()?;
        let mut index = self.index();
        // Cut a line that makes no sense and read the files it covered.
        let read = index.catch_up();
        match read.map_err(|error| self.index_failed(&error))? {
            Some(changed) => self.announce(&index, &changed),
            None => scope = Some(Scope::Rebuild),
        }
        if index.is_empty() {
            scope = Some(Scope::Rebuild);
        }
        index.trim().map_err(|error| self.index_failed(&error))?;
        let note = gate
            .left()
            .map_err(|error| failed(&self.paths.private("write.lock"), &error))?;
        if let Some(note) = note {
            scope = scope
                .or_else(|| Some(serde_json::from_slice(&note).map_or(Scope::All, Scope::Named)));
        }
        if let Some(scope) = scope {
            let changed = self.settle(&mut index, scope)?;
            self.announce(&index, &changed);
            gate.clear()
                .map_err(|error| failed(&self.paths.private("write.lock"), &error))?;
        }
        Ok((gate, index))
    }

    fn append(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        relaxed: bool,
    ) -> Result<Vec<Appended>, LogError> {
        validate(workspace, writes)?;
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        let (mut gate, mut index) = self.enter()?;
        self.check_lengths(&mut index, workspace, writes)?;
        let plans = writes
            .iter()
            .map(|write| plan(write, &self.found(&index, workspace, write)?))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(joined) = combine(&plans)? {
            return Ok(joined);
        }
        let commit = index.last + 1;
        let landing: Vec<_> = writes
            .iter()
            .zip(&plans)
            .filter_map(|(write, plan)| match plan {
                Plan::Append(first) => Some((write, *first)),
                _ => None,
            })
            .collect();
        let mut reach: Vec<_> = landing
            .iter()
            .map(|(write, first)| {
                let last = first + write.entries.len() as u64 - 1;
                (write.conversation.to_owned(), last)
            })
            .collect();
        if landing.len() == 1 && landing[0].0.entries.len() == 1 {
            reach.clear();
        }
        let mut files = Vec::new();
        let mut written = Vec::new();
        let mut appended = Vec::new();
        for (write, first) in &landing {
            let name = (workspace, write.conversation);
            let at = index.end(workspace, write.conversation);
            let mut text = Vec::new();
            let rows = record::write(&mut text, at, name, *first, commit, &reach, write.entries)
                .map_err(|error| LogError::Store(error.into()))?;
            appended.extend(rows.iter().map(|row| Appended {
                position: row.position,
                new: true,
            }));
            written.push((write.conversation.to_owned(), rows));
            files.push(Lines {
                path: self.paths.conversation(workspace, write.conversation),
                at,
                text,
            });
        }
        // Only one file can be cut after its last sync and still end between
        // two appends.
        let relaxed = relaxed && files.len() == 1;
        // Let readers go on while the files sync. Nobody else may change
        // the index outside the gate.
        drop(index);
        let note: Vec<_> = landing
            .iter()
            .map(|(write, _)| (workspace, write.conversation))
            .collect();
        let noted = serde_json::to_vec(&note)
            .map_err(io::Error::from)
            .and_then(|note| gate.note(&note));
        let result = noted
            .map_err(|error| failed(&self.paths.private("write.lock"), &error))
            .and_then(|()| {
                files.iter().try_for_each(|file| {
                    file.land(&self.files, relaxed)
                        .map_err(|e| failed(&file.path, &e))
                })
            });
        let mut index = self.index();
        let result = result.and_then(|()| {
            index
                .publish(vec![Change {
                    commit,
                    workspace: workspace.to_owned(),
                    relaxed,
                    written,
                    ..Change::default()
                }])
                .map_err(|error| self.index_failed(&error))
        });
        match result {
            Ok(changed) => {
                self.announce(&index, &changed);
                // A note left behind only makes the next writer look again.
                let _ = gate.clear();
                Ok(appended)
            }
            Err(error) => {
                // Take the lines back, or leave the note for the next writer.
                let undone = files.iter().all(|file| file.undo(&self.files).is_ok());
                if undone && index.trim().is_ok() {
                    let _ = gate.clear();
                }
                Err(error)
            }
        }
    }

    /// Settle conversations whose files another program changed.
    fn check_lengths(
        &self,
        index: &mut Index,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<(), LogError> {
        let mut changed = Vec::new();
        for write in writes {
            let path = self.paths.conversation(workspace, write.conversation);
            let length = existing(&path, fs::metadata(&path))?.map_or(0, |found| found.len());
            if length != index.end(workspace, write.conversation) {
                changed.push((workspace.to_owned(), write.conversation.to_owned()));
            }
        }
        if !changed.is_empty() {
            let changed = self.settle(index, Scope::Named(changed))?;
            self.announce(index, &changed);
        }
        Ok(())
    }

    /// What `plan` needs to know about a write.
    fn found(&self, index: &Index, workspace: &str, write: &Write<'_>) -> Result<Found, LogError> {
        let Some(held) = index.conversation(workspace, write.conversation) else {
            return Ok(Found::default());
        };
        let place = |row: &Row, body| Wanted::new((workspace, write.conversation, row), body);
        let mut wanted = Vec::new();
        for entry in write.entries {
            wanted.extend(held.row(&entry.id).map(|row| place(row, true)));
            // An answered entry only has to exist.
            let answers = entry.answers.as_deref().and_then(|id| held.row(id));
            wanted.extend(answers.map(|row| place(row, false)));
        }
        match bodies::load(&self.paths, &self.files, wanted)? {
            Loaded::Entries(entries) => Ok(Found {
                newest: held.rows.len() as u64,
                entries,
            }),
            Loaded::Moved(keys) => Err(self.unreadable(&keys)),
        }
    }

    fn unreadable(&self, keys: &[Key]) -> LogError {
        let path = keys.first().map_or_else(
            || self.paths.root().to_owned(),
            |(workspace, conversation)| self.paths.conversation(workspace, conversation),
        );
        LogError::Store(format!("{} changed while it was read. Try again.", path.display()).into())
    }
}

impl Lines {
    fn land(&self, files: &OpenFiles, relaxed: bool) -> io::Result<()> {
        if self.at == 0
            && let Some(folder) = self.path.parent()
        {
            fs::create_dir_all(folder)?;
        }
        let file = files.created(&self.path)?;
        write_at(file.as_file(), &self.text, self.at)?;
        if !relaxed {
            file.as_file().sync_data()?;
            if self.at == 0
                && let Some(folder) = self.path.parent()
            {
                sync_directory(folder)?;
            }
        }
        Ok(())
    }

    fn undo(&self, files: &OpenFiles) -> io::Result<()> {
        if self.at == 0 {
            files.forget(&self.path);
            return match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        files.existing(&self.path)?.as_file().set_len(self.at)
    }
}

impl Log for FileLog {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        self.0.append(workspace, writes, false)
    }

    fn append_relaxed(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        if !hold.alive() {
            return Err(LogError::Lost);
        }
        self.0.append(workspace, writes, true)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        let mut moved = Vec::new();
        for attempt in 0..3 {
            if !moved.is_empty() {
                // Removed meanwhile, or changed by another program.
                let (_gate, mut index) = self.0.enter()?;
                let keys = std::mem::take(&mut moved);
                let scope = if attempt == 1 {
                    Scope::Named(keys)
                } else {
                    Scope::Reread(keys)
                };
                let changed = self.0.settle(&mut index, scope)?;
                self.0.announce(&index, &changed);
            }
            let wanted = self
                .0
                .current()?
                .select(query)
                .into_iter()
                .map(|placed| {
                    let body = !query.omit_bodies.contains(&placed.2.kind.as_str());
                    Wanted::new(placed, body)
                })
                .collect();
            match bodies::load(&self.0.paths, &self.0.files, wanted)? {
                Loaded::Entries(entries) => return Ok(entries),
                Loaded::Moved(keys) => moved = keys,
            }
        }
        Err(self.0.unreadable(&moved))
    }

    fn revision(&self, workspace: &str, id: &str) -> Result<Option<Revision>, LogError> {
        let index = self.0.current()?;
        Ok(index.conversation(workspace, id).and_then(|held| {
            let (first, last) = (held.rows.first()?, held.rows.last()?);
            Some(Revision {
                generation: first.commit,
                position: last.position,
                id: last.id.clone(),
            })
        }))
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        self.0.holds.take(&[key.to_owned()])
    }

    fn hold_many_in(
        &self,
        _workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        Ok(self.0.holds.take(keys)?.map(|hold| vec![hold]))
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        // Subscribe before anyone else can apply a later append.
        let index = self.0.current()?;
        let feed = self.0.feeds.subscribe();
        drop(index);
        Ok(Box::new(FileWatch {
            log: Arc::clone(&self.0),
            feed,
        }))
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        if workspace.trim().is_empty() || conversations.iter().any(|name| name.trim().is_empty()) {
            return Err(LogError::Invalid(
                "a log workspace and conversation are nonblank".into(),
            ));
        }
        let (mut gate, mut index) = self.0.enter()?;
        let mut keys: Vec<Key> = Vec::new();
        for conversation in conversations {
            let path = self.0.paths.conversation(workspace, conversation);
            if index.conversation(workspace, conversation).is_some()
                || existing(&path, fs::metadata(&path))?.is_some()
            {
                keys.push((workspace.to_owned(), (*conversation).to_owned()));
            }
        }
        if keys.is_empty() {
            return Ok(());
        }
        let lock = self.0.paths.private("write.lock");
        serde_json::to_vec(&keys)
            .map_err(io::Error::from)
            .and_then(|note| gate.note(&note))
            .map_err(|error| failed(&lock, &error))?;
        self.0.remove_all(&mut index, keys)?;
        gate.clear().map_err(|error| failed(&lock, &error))
    }
}

struct FileWatch {
    log: Arc<Inner>,
    feed: Subscription,
}

impl Watch for FileWatch {
    fn wait(&mut self, timeout: Duration) -> Result<Vec<Changed>, LogError> {
        let started = Instant::now();
        loop {
            drop(self.log.current()?);
            let left = timeout.saturating_sub(started.elapsed());
            let changes = self.feed.wait(left.min(POLL))?;
            if !changes.is_empty() || left.is_zero() {
                return Ok(changes);
            }
        }
    }
}
