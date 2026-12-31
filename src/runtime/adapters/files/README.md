# File storage

`FileLog` keeps the runtime's log in plain files, and `LocalFiles` the files
beside it. The host picks a folder for each, and a home workspace whose files
sit directly in it. Other workspaces get a folder named `@<workspace>`.

```text
<log>/<conversation>.jsonl     one entry per line: the only record
<log>/.store/index.jsonl       each entry's header and place, in append order
<log>/.store/write.lock        locked by the one process that is writing
<log>/.store/locks/            one locked file for each hold
<log>/.store/cut/              lines recovery could not use
<files>/<sha256>               a file's bytes, exactly as given
<files>/.store/uploads/        the ids providers gave a file
```

Characters that some platform refuses in a file name are written as `%XX`, as
are capitals. Long names are cut and end in a hash.

## Conversation files

```json
{"position":2,"commit":57,"id":"...","kind":"message","metadata":{},"body":{}}
```

`commit` numbers appends across the whole log. The first line also names the
workspace and conversation. When an append writes more than one entry, its
first line in each file has `with`, the position it reaches in every
conversation it writes.

An append takes `write.lock`, writes and syncs its lines, then adds one line to
the index. Readers go by the index, so they see an append only when all of it is
on disk. `append_relaxed` skips the sync when it writes one conversation.

Files stay readable and can be copied while the log is open. Deleting one
deletes its conversation. An edit is noticed when it changes the file's length
or place. The log then reads that file again up to the first line that is not
the next entry, and moves the rest to `.store/cut`. Edit only while Syzygy is
closed, or an append can meet a half-saved file. Never delete `.store` while it
is open.

## After a crash

A writer first notes in `write.lock` which conversations it writes. The next
process to lock it, or to open the log, finds the note and compares those files
with the index. Lines past the index are recorded if `with` shows that the
whole append landed, and cut otherwise. Opening the log compares every file, so
it also covers a power failure, which can lose the end of relaxed output and of
the index. Without an index, the log rebuilds it from the conversation files.

A removal is written to `.store/removing.json` before any file goes, and
finishes later if it is interrupted or another program keeps a file open.

## Holds and watches

A hold locks a file, which the operating system releases when its process ends.
It cannot be lost while its holder lives. A watch looks at the index's length
every 10 milliseconds, and hears of this process's own appends at once.

## Limits

- Use a local disk. Network folders do not keep these locking and syncing
  promises.
- One append happens at a time across the log.
- Each process keeps every entry's header in memory, and bodies on disk.
- The index only grows. It keeps the headers of removed conversations, not their
  text. Deleting `.store/index.jsonl` while Syzygy is closed rebuilds it
  without them.
- Text is not encrypted. The folder is private on Unix. On Windows it has the
  permissions of the folder above it.

## Tests

`tests/store.rs` runs the shared guarantees, with processes killed while they
write, and `tests/recovery.rs` every partial write, lost index and outside edit.
`tests/engine.rs` runs engine scenarios. For timings, run
`cargo test --release -p syzygy-adapter-files --test store perf_probe -- --ignored --nocapture`.
