# PostgreSQL storage

`PostgresLog` keeps conversation logs in one PostgreSQL database and creates
its tables on first connect. Each append locks its conversation's counter row,
then joins an entry already committed under the same id, checks the position
the writer expected, and takes the next sequence, all in one transaction. So
concurrent writers get gapless numbers, and of several writers that expect the
same last entry, exactly one lands. Entry bodies are stored as JSON text because JSONB rejects the `\u0000`
escape that tool output can contain. Connections do not use TLS, so point it
only at a loopback or otherwise trusted server.

`documents` keeps JSON documents in one table, for hosts that keep records
rather than a log, such as FCA. A document lives at a collection, workspace and
id. Its revision lets a write create it only when nothing is stored there, or
replace it only at the revision the writer read. Writes run in transactions
that can first take an advisory lock on a name, so writers to one workspace
take turns, and a transaction can send a notice that listeners receive when it
commits. The host names the table and supplies its schema, with the generated
columns and indexes its queries use, and writes queries as SQL predicates with
typed parameters. Every error says what to do next: retry a conflict, treat an
unavailable database as leaving a commit's outcome unknown, or give up on a
rejected statement. Connections come from a small pool and do not use TLS.

The tests need the test database that `scripts/postgres.ps1` starts. They run
the shared log guarantees, concurrent and competing appends, and the turn
engine's lifecycle:
lost acknowledgements, reopening, competing sessions, and a process exiting
mid-tool. The document tests cover conditional writes, typed queries,
uncommitted work, lock turns, notices and error kinds. Each test works in a
schema of its own.
