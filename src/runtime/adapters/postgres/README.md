# PostgreSQL storage

`PostgresLog` keeps conversation logs in one PostgreSQL database and creates
its tables on first connect. Each append locks its conversation's counter row,
then joins an entry already committed under the same id, checks the position
the writer expected, and takes the next sequence, all in one transaction. So
concurrent writers get gapless numbers, and of several writers that expect the
same last entry, exactly one lands. Entry bodies are stored as JSON text because JSONB rejects the `\u0000`
escape that tool output can contain. Connections do not use TLS, so point it
only at a loopback or otherwise trusted server.

The tests need the test database that `scripts/postgres.ps1` starts. They run
the shared log guarantees, concurrent and competing appends, and the turn
engine's lifecycle:
lost acknowledgements, reopening, competing sessions, and a process exiting
mid-tool. Each test works in a schema of its own.
