# sqlite-doctor-drizzle

Checks pending Drizzle migrations for SQLite table rebuilds that delete or orphan rows. It runs them with the
project's own drizzle-orm 0.45 better-sqlite3 migrator on a copy of the database, records every statement the
connection executes, and scans that SQL with [sqlite-doctor](https://github.com/kholdrex/sqlite-doctor).

```bash
npm install --save-dev sqlite-doctor-drizzle
npx sqlite-doctor-drizzle --database sqlite.db
npx sqlite-doctor-drizzle --base origin/main   # in CI: no database needed
```

The `sqlite-doctor` binary (0.3.0 or newer) must be on `PATH` or named by `SQLITE_DOCTOR`. Exit codes: `0` nothing
fails the check, `1` something does, `2` the check is incomplete or failed. By default every finding fails it; in
CI, `--fail-on SQLD001,SQLD003,SQLD004,rows` (from 0.2.0; `SQLD004` needs the sqlite-doctor 0.5.0 binary) fails on
rebuilds that can delete or change child rows, drop indexes and triggers or change a foreign key's `ON DELETE` action, and on a table that has fewer rows after migrating, and lets the `SQLD002` that Drizzle's
generated rebuilds get pass. Row counts are compared by table name, so a table name absent after migrating is
ignored and a deletion that inserts make up for passes. With `--base`, a migration added since that revision whose journal `when` is not
later than the newest one already run is skipped by the migrator, and from 0.2.0 the check reports it as incomplete. Run `npx sqlite-doctor-drizzle --help` for the options
and see the [Drizzle section](https://github.com/kholdrex/sqlite-doctor#drizzle) of the main README.
