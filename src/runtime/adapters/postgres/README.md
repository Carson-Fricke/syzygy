# PostgreSQL storage

`PostgresLog` keeps the runtime's log in one PostgreSQL table, one row per
entry, and creates the table and its indexes when it opens. An append locks
each conversation it writes with a transaction-scoped advisory lock, joins
entries that already landed with the same content, checks the position the
writer expected, and numbers the new entries, all in one transaction. So
concurrent writers get gapless positions, and of several writers that expect
the same newest position, exactly one lands. A failed commit is checked by
reading its entries back, never by writing them again. Bodies are stored as
JSON text because JSONB rejects the `\u0000` escape that tool output can
contain; metadata is JSONB so queries can match it. Each commit sends one
notice per conversation to the log's channel, which `watch` listens on. A hold
is a session advisory lock on a connection of its own, so PostgreSQL releases
it when the holder's connection closes. Advisory lock names include the schema
and table, so logs in different schemas never contend. Connections come from a
small pool and do not use TLS, so point it only at a loopback or otherwise
trusted server.

`PostgresLog::connect_with` takes a URL and `Settings` naming the table, the
notice channel, the pool size and the timeouts. A hold's `alive` checks its
connection, since the lock ends with it.

The tests need the test database that `scripts/postgres.ps1` starts. They run
the shared log guarantees, concurrent and competing appends, JSON text that
JSONB cannot hold, a hold that ends with its connection, and the conversation
engine's lifecycle: lost acknowledgements, reopening, competing workers, and a
process exiting mid-call, whose call is sealed as interrupted and never run
again. Each test works in a schema of its own.
