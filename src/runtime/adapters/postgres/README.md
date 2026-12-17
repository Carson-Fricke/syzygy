# PostgreSQL storage

`PostgresLog` keeps the runtime's log in one PostgreSQL table, one row per
entry, and creates the table and its indexes when it opens. An append takes
transaction-scoped advisory locks in key order for every conversation it
writes or checks, including ones that do not yet exist. It joins matching
entries, checks expected positions, and numbers new entries in the same
transaction. A read-only position check creates no row or notice. Concurrent
writers get gapless positions. When several writers expect the same newest
position, exactly one lands. A confirmed conflict retries all read-only
checks. An unknown commit outcome is resolved by reading back the entries.

Bodies are stored as JSON text because JSONB rejects the `\u0000` escape that
tool output can contain. Metadata is JSONB so queries can match it. Each
commit sends one notice per changed conversation to the channel that `watch`
listens on. A hold is a session advisory lock on a dedicated connection, so
PostgreSQL releases it when that connection closes. Advisory lock names
include the schema and table, so logs in different schemas never contend.
Connections come from a small pool and do not use TLS, so point it only at
a loopback or otherwise trusted server.

`PostgresLog::files` is the file store beside the log: bytes in the log
table's `_files` table by workspace and SHA-256, and providers' uploads in its
`_uploads` table, which forgets a file's uploads with the file. Opening the
log creates both.

`PostgresLog::connect_with` takes a URL and `Settings` naming the table, the
notice channel, the pool size and the timeouts. A hold's `alive` checks its
connection, since the lock ends with it.

The tests need the test database that `scripts/postgres.ps1` starts. They run
the shared log guarantees, concurrent and competing appends, JSON text that
JSONB cannot hold, a hold that ends with its connection, and the conversation
engine's lifecycle: lost acknowledgements, reopening, competing workers, and a
process exiting mid-call, whose call is sealed as interrupted and never run
again. Each test works in a schema of its own.
