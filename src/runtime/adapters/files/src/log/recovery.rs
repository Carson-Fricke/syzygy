//! Making the index and the conversation files agree after a crash, a power
//! failure or an edit by another program. Everything here runs inside the
//! gate.
//!
//! A file longer than the index says holds appends whose writer died before
//! recording them. Each is recorded when all of it landed and cut otherwise.
//! A file that disagrees with the index in any other way is read again from
//! its start, keeping its entries up to the first that makes no sense. Cut
//! lines are put aside in `.store/cut`, never destroyed.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use syzygy_runtime_storage::{Changed, LogError, read_projection, replace_projection};

use super::{
    Inner,
    index::{Change, Index, Written},
    record::{Parsed, named, parse},
};
use crate::{existing, failed, gate::open, sync_directory};

/// A workspace and a conversation in it.
pub(super) type Key = (String, String);

pub(super) enum Scope {
    /// Every conversation, on disk or in the index.
    All,
    /// The same, when the index lost lines or was never there.
    Rebuild,
    /// These, comparing lengths.
    Named(Vec<Key>),
    /// These, reading them from their start.
    Reread(Vec<Key>),
}

/// A conversation's file that has more, less or other than the index says.
struct Differing {
    key: Key,
    path: PathBuf,
    length: u64,
    /// Entries past the indexed ones, or every entry when `whole`.
    parsed: Parsed,
    whole: bool,
}

/// Removed conversations whose files are still there, and why.
type Stuck = Vec<(Key, io::Error)>;

const REMOVING: &str = "removing.json";

impl Inner {
    /// Make the index and the files in `scope` agree.
    pub(super) fn settle(&self, index: &mut Index, scope: Scope) -> Result<Vec<Changed>, LogError> {
        let rebuild = matches!(scope, Scope::Rebuild);
        let mut changes = Vec::new();
        if index.is_empty() {
            // From here on an empty file means that the index was lost.
            changes.push(Change::default());
        }
        let (mut changed, stuck) = self.finish_removals(index)?;
        let reread = matches!(scope, Scope::Reread(_));
        let keys = match scope {
            Scope::All | Scope::Rebuild => self.every_conversation(index)?,
            Scope::Named(keys) | Scope::Reread(keys) => {
                if let Some((key, error)) = stuck.iter().find(|(key, _)| keys.contains(key)) {
                    return Err(failed(&self.paths.conversation(&key.0, &key.1), error));
                }
                keys
            }
        };
        let stuck: HashSet<_> = stuck.into_iter().map(|(key, _)| key).collect();
        let mut differing = Vec::new();
        let mut absent = HashSet::new();
        for key in keys.into_iter().filter(|key| !stuck.contains(key)) {
            let path = self.paths.conversation(&key.0, &key.1);
            let length = existing(&path, fs::metadata(&path))?.map_or(0, |found| found.len());
            if length == 0 {
                if index.conversation(&key.0, &key.1).is_some() {
                    changes.push(Change {
                        commit: index.last + 1,
                        workspace: key.0.clone(),
                        removed: vec![key.1.clone()],
                        ..Change::default()
                    });
                }
                absent.insert(key);
                continue;
            }
            differing.extend(compare(index, key, path, length, reread)?);
        }
        cut_partial_append(index, &mut differing, rebuild.then_some(&absent));
        for file in &differing {
            self.cut(file)?;
            if !rebuild && !file.parsed.rows.is_empty() {
                File::options()
                    .write(true)
                    .open(&file.path)
                    .and_then(|file| file.sync_data())
                    .map_err(|error| failed(&file.path, &error))?;
            }
        }
        changes.extend(record(index, differing));
        if !changes.is_empty() {
            let path = self.paths.private(super::INDEX);
            let recorded = index.publish(changes).and_then(|changed| {
                index.sync()?;
                Ok(changed)
            });
            changed.extend(recorded.map_err(|error| failed(&path, &error))?);
        }
        Ok(changed)
    }

    fn every_conversation(&self, index: &Index) -> Result<Vec<Key>, LogError> {
        let mut keys: HashMap<PathBuf, Key> = index
            .conversations()
            .map(|(workspace, conversation)| {
                (
                    self.paths.conversation(workspace, conversation),
                    (workspace.to_owned(), conversation.to_owned()),
                )
            })
            .collect();
        let mut folders = vec![self.paths.root().to_owned()];
        while let Some(folder) = folders.pop() {
            let names = fs::read_dir(&folder).map_err(|error| failed(&folder, &error))?;
            for path in names.flatten().map(|name| name.path()) {
                let workspace = path
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b"@"));
                if workspace && folder == self.paths.root() && path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|kind| kind == "jsonl")
                    && !keys.contains_key(&path)
                    // A copy or a renamed file is not this store's.
                    && let Some(key) = first_line(&path)?.as_deref().and_then(named)
                    && self.paths.conversation(&key.0, &key.1) == path
                {
                    keys.insert(path, key);
                }
            }
        }
        Ok(keys.into_values().collect())
    }

    /// Remove lines past the last entry that counts. Whole lines are kept
    /// aside, since an edit by another program may have put them there.
    fn cut(&self, file: &Differing) -> Result<(), LogError> {
        let end = file.parsed.end;
        if end == file.length {
            return Ok(());
        }
        let result = (|| {
            let rest = read_from(&file.path, end)?;
            if rest.contains(&b'\n') {
                let folder = self.paths.private("cut");
                fs::create_dir_all(&folder)?;
                let path = (1u32..)
                    .map(|n| folder.join(format!("{}+{n}.jsonl", self.aside(&file.key))))
                    .find(|path| !path.exists())
                    .expect("some number is free");
                replace_projection(&path, &rest)?;
            }
            if end == 0 {
                return fs::remove_file(&file.path);
            }
            let file = open(&file.path)?;
            file.set_len(end)?;
            file.sync_all()
        })();
        result.map_err(|error| failed(&file.path, &error))
    }

    /// The start of the names under which a conversation's cut lines are kept.
    fn aside(&self, (workspace, conversation): &Key) -> String {
        let path = self.paths.conversation(workspace, conversation);
        let inside = path.strip_prefix(self.paths.root()).unwrap_or(&path);
        inside
            .with_extension("")
            .to_string_lossy()
            .replace(['/', '\\'], "+")
    }

    /// Remove these conversations, all or none of them.
    pub(super) fn remove_all(&self, index: &mut Index, keys: Vec<Key>) -> Result<(), LogError> {
        let path = self.paths.private(REMOVING);
        let mut removing = self.removing()?;
        removing.extend(keys);
        serde_json::to_vec(&removing)
            .map_err(io::Error::from)
            .and_then(|text| replace_projection(&path, &text))
            .map_err(|error| failed(&path, &error))?;
        let (changed, stuck) = self.finish_removals(index)?;
        self.announce(index, &changed);
        match stuck.first() {
            None => Ok(()),
            Some((key, error)) => Err(failed(&self.paths.conversation(&key.0, &key.1), error)),
        }
    }

    fn removing(&self) -> Result<Vec<Key>, LogError> {
        let path = self.paths.private(REMOVING);
        match read_projection(&path) {
            // It is replaced whole, so it always parses.
            Ok(text) => Ok(text
                .and_then(|text| serde_json::from_slice(&text).ok())
                .unwrap_or_default()),
            Err(error) => Err(LogError::Store(
                format!("cannot read {}: {error:?}", path.display()).into(),
            )),
        }
    }

    /// Finish removals that were decided, and return any file that another
    /// program keeps from being deleted.
    fn finish_removals(&self, index: &mut Index) -> Result<(Vec<Changed>, Stuck), LogError> {
        let removing = self.removing()?;
        if removing.is_empty() {
            return Ok(Default::default());
        }
        let mut removed: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (workspace, conversation) in &removing {
            if index.conversation(workspace, conversation).is_some() {
                removed
                    .entry(workspace)
                    .or_default()
                    .push(conversation.clone());
            }
        }
        let changes: Vec<_> = removed
            .into_iter()
            .map(|(workspace, removed)| Change {
                commit: index.last + 1,
                workspace: workspace.to_owned(),
                removed,
                ..Change::default()
            })
            .collect();
        // Reach the disk before the files go. Otherwise an append that also
        // wrote to a removed conversation would look cut short.
        let changed = index
            .publish(changes)
            .and_then(|changed| {
                index.sync()?;
                Ok(changed)
            })
            .map_err(|error| failed(&self.paths.private(super::INDEX), &error))?;
        let mut stuck = Vec::new();
        for key in removing {
            let path = self.paths.conversation(&key.0, &key.1);
            self.files.forget(&path);
            match fs::remove_file(&path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => stuck.push((key, error)),
                _ => {
                    path.parent()
                        .map_or(Ok(()), sync_directory)
                        .map_err(|error| failed(&path, &error))?;
                    self.forget_cut(&key);
                }
            }
        }
        let path = self.paths.private(REMOVING);
        let left: Vec<_> = stuck.iter().map(|(key, _)| key).collect();
        let done = if left.is_empty() {
            fs::remove_file(&path)
        } else {
            serde_json::to_vec(&left)
                .map_err(io::Error::from)
                .and_then(|text| replace_projection(&path, &text))
        };
        done.map_err(|error| failed(&path, &error))?;
        Ok((changed, stuck))
    }

    /// Delete the lines cut from a removed conversation.
    fn forget_cut(&self, key: &Key) {
        let start = format!("{}+", self.aside(key));
        let Ok(names) = fs::read_dir(self.paths.private("cut")) else {
            return;
        };
        for path in names.flatten().map(|name| name.path()) {
            let number = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(&start));
            if number.is_some_and(|number| number.bytes().all(|byte| byte.is_ascii_digit())) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// How the file differs from the index, if it does.
fn compare(
    index: &Index,
    key: Key,
    path: PathBuf,
    length: u64,
    reread: bool,
) -> Result<Option<Differing>, LogError> {
    let name = (key.0.as_str(), key.1.as_str());
    let held = index.conversation(name.0, name.1);
    let (end, settled) = held.map_or((0, 0), |held| (held.end(), held.settled));
    if !reread && length >= end {
        if length == end && settled == end {
            return Ok(None);
        }
        // Read what may not have reached the disk again, with what is new.
        let rows = held.map_or(&[][..], |held| &held.rows);
        let sure = rows.partition_point(|row| row.at < settled);
        let commit = sure.checked_sub(1).map_or(0, |last| rows[last].commit);
        let bytes = read_from(&path, settled).map_err(|error| failed(&path, &error))?;
        let mut parsed = parse(&bytes, settled, sure as u64, commit, name);
        let unsure = &rows[sure..];
        if !parsed.damaged && parsed.rows.starts_with(unsure) {
            parsed.rows.drain(..unsure.len());
            if parsed.rows.is_empty() && parsed.end == length {
                return Ok(None);
            }
            return Ok(Some(Differing {
                key,
                path,
                length,
                parsed,
                whole: false,
            }));
        }
    }
    let bytes = read_from(&path, 0).map_err(|error| failed(&path, &error))?;
    let parsed = parse(&bytes, 0, 0, 0, name);
    if held.is_some_and(|held| held.rows == parsed.rows) && parsed.end == length {
        return Ok(None);
    }
    Ok(Some(Differing {
        key,
        path,
        length,
        parsed,
        whole: true,
    }))
}

/// Drop the newest append if the index never saw it and it did not land
/// everywhere it should. Its writer died, and nothing was written since. An
/// older append landed whole, whatever became of its conversations.
///
/// An index that lost lines may have lost a removal. Then `absent` lists the
/// indexed conversations without a file, and one without either counts too.
fn cut_partial_append(index: &Index, differing: &mut [Differing], absent: Option<&HashSet<Key>>) {
    let rows = differing.iter().flat_map(|file| &file.parsed.rows);
    let newest = rows.map(|row| row.commit).max().unwrap_or(0);
    if newest <= index.last {
        return;
    }
    let landed = |workspace: &str, conversation: &str, position: u64| {
        let file = differing
            .iter()
            .find(|file| file.key.0 == workspace && file.key.1 == conversation);
        let found = file.and_then(|file| {
            let rows = &file.parsed.rows;
            rows.iter().find(|row| row.position == position)
        });
        let gone = absent.is_some_and(|absent| {
            file.is_none_or(|file| file.parsed.rows.is_empty())
                && (index.conversation(workspace, conversation).is_none()
                    || absent.contains(&(workspace.to_owned(), conversation.to_owned())))
        });
        found.is_some_and(|row| row.commit == newest) || gone
    };
    let partial: HashSet<String> = differing
        .iter()
        .filter(|file| {
            file.parsed.reaches.iter().any(|(commit, reach)| {
                *commit == newest
                    && !reach.iter().all(|(conversation, position)| {
                        landed(&file.key.0, conversation, *position)
                    })
            })
        })
        .map(|file| file.key.0.clone())
        .collect();
    for file in differing {
        while let Some(row) = file.parsed.rows.last()
            && row.commit == newest
            && partial.contains(&file.key.0)
        {
            file.parsed.end = row.at;
            file.parsed.rows.pop();
        }
    }
}

/// The index lines that bring the index up to date with the files.
fn record(index: &Index, differing: Vec<Differing>) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut appends: BTreeMap<(u64, String), Written> = BTreeMap::new();
    for file in differing {
        let (workspace, conversation) = file.key;
        if file.whole {
            let known = index.conversation(&workspace, &conversation).is_some();
            if !known && file.parsed.rows.is_empty() {
                continue;
            }
            let written = if file.parsed.rows.is_empty() {
                Vec::new()
            } else {
                vec![(conversation.clone(), file.parsed.rows)]
            };
            changes.push(Change {
                commit: index.last,
                workspace,
                removed: vec![conversation],
                written,
                ..Change::default()
            });
            continue;
        }
        for row in file.parsed.rows {
            let written = appends.entry((row.commit, workspace.clone())).or_default();
            match written.last_mut() {
                Some((name, rows)) if *name == conversation => rows.push(row),
                _ => written.push((conversation.clone(), vec![row])),
            }
        }
    }
    changes.extend(
        appends
            .into_iter()
            .map(|((commit, workspace), written)| Change {
                commit,
                workspace,
                written,
                ..Change::default()
            }),
    );
    changes
}

fn read_from(path: &Path, at: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(at))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn first_line(path: &Path) -> Result<Option<Vec<u8>>, LogError> {
    let Some(file) = existing(path, File::open(path))? else {
        return Ok(None);
    };
    let mut line = Vec::new();
    BufReader::new(file)
        .read_until(b'\n', &mut line)
        .map_err(|error| failed(path, &error))?;
    Ok(Some(line))
}
