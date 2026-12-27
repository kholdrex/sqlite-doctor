# sqlite-doctor

Checks SQLite migrations for table rebuilds that can delete or change dependent rows, or drop indexes and
triggers.

A migration file alone often does not show the problem: the migration tool can wrap it in a transaction, where
SQLite ignores `PRAGMA foreign_keys = OFF`, so with foreign keys on the rebuild can delete or change child rows
anyway (see [Why this exists](#why-this-exists)). So check the SQL that runs:

- Rails: add the `sqlite_doctor` gem and run `bin/rails sqlite_doctor:check` ([Rails](#rails)).
- Drizzle with better-sqlite3: `npx sqlite-doctor-drizzle --database sqlite.db` ([Drizzle](#drizzle)).
- Anything else: one SQL input with the starting schema, the connection's `PRAGMA foreign_keys` state and the
  transaction the migrations run in ([Other migration tools](#other-migration-tools)).

All of them need the `sqlite-doctor` binary:

```bash
cargo install sqlite-doctor
sqlite-doctor --version
```

Release archives for Linux x86_64 and macOS arm64, with SHA-256 checksums, are on the
[releases page](https://github.com/kholdrex/sqlite-doctor/releases), and `cargo binstall sqlite-doctor` installs
one without compiling. In GitHub Actions on those runners, `kholdrex/sqlite-doctor@v0.5.0` installs the 0.5.0
binary after checking its SHA-256. Building from source needs Rust 1.88 or newer.

`sqlite-doctor input.sql` scans one SQL input; pass `-` to read from stdin and add `--format json` for CI. Exit
code `0` means nothing found, `1` means at least one finding, `2` means bad arguments, an unreadable file or an
incomplete check (see [Directives](#directives-for-migration-adapters)). The Rails and Drizzle checks can choose
which findings fail; see their sections.

From Rust, `sqlite_doctor::check_sql` returns the same findings; see the [API docs](https://docs.rs/sqlite-doctor).

## JSON output

```json
{
  "version": 1,
  "source": "migration.sql",
  "complete": true,
  "incomplete": [],
  "findings": [
    {
      "code": "SQLD003",
      "title": "table rebuild may drop an index or trigger",
      "line": 4,
      "related_line": 1,
      "location": { "source": "migration.sql", "line": 4, "synthetic": false },
      "related_location": { "source": "migration.sql", "line": 1, "synthetic": false },
      "detail": "...",
      "remediation": "..."
    }
  ]
}
```

`complete` is `true` when `incomplete` is empty. It does not show that the input holds everything the migration
ran: that is up to whoever wrote the input. `source` is the path as given, or `-` for stdin. `line` is the one-based line of the statement the finding is
about, and `related_line` the line of the reference, index or trigger it concerns, or `null`. `location` and
`related_location` say where those lines came from (see below); without directives they repeat `source` and the
line. `complete` is `false` when the input marks the check as incomplete, and `incomplete` lists each reason with
its line. `code` and the meaning of each field are stable within `version` 1. Later releases may add codes and
fields, so ignore the ones you don't know. `title`, `detail` and `remediation` are text for people and may be
reworded in any release.

## Directives for migration adapters

A migration tool runs more SQL than its migration files hold: it opens the transaction, sets connection state and
records the migration. An adapter that runs the migrations and hands the executed SQL to `sqlite-doctor` can mark
where each line came from with comment lines, which SQLite ignores:

| Directive | Following lines |
| --- | --- |
| `-- sqlite-doctor:file <line> <path>` | come from `<path>`, starting at line `<line>` |
| `-- sqlite-doctor:migration <name>` | were recorded while migration `<name>` ran, with no file line |
| `-- sqlite-doctor:synthetic <text>` | were added by the migration runner, for example its `BEGIN` and `COMMIT` |
| `-- sqlite-doctor:incomplete <reason>` | (none) the check did not see everything, so the exit code is `2` |

An origin directive applies until the next one, and directive lines are not counted as lines of the file. A
directive is a line comment that starts its line, outside any string, quoted identifier or block comment; an unknown
or malformed `-- sqlite-doctor:` directive makes the check incomplete. Directives only relabel locations or mark the
check incomplete: no directive removes a finding. Findings are still printed for an incomplete check, but the exit
code is `2`, so a wrapper must not treat that run as passing. Directives need sqlite-doctor 0.3.0 or newer: older
versions read them as plain comments, so an adapter should check that the JSON output has a `complete` field.

An adapter writes:

- each argument on one line: replace line breaks and other control characters in a path, name or reason, or write
  `incomplete` instead of a directive it cannot represent;
- the starting schema, then the initial `PRAGMA foreign_keys` state of the connection that runs the migrations;
- the statements that connection ran successfully, in order, including the runner's own transaction and `PRAGMA`
  statements marked `synthetic` or labelled with the migration they run for, each ended outside any comment (as `SqliteDoctor::Capture.terminate` in
  `contrib/rails` does) so a trailing comment cannot swallow what follows;
- `incomplete` when the migration failed, a statement failed (SQLite can roll back the whole transaction on a
  failure), a statement's outcome is unknown, a second connection ran migration SQL, or the pending migrations are
  not known. Having no pending migrations does not by itself make the check incomplete.

A wrapper that pipes an adapter into `sqlite-doctor` must also fail when the adapter exits with an error: a capture
cut short can look like a complete one. Input that ends inside a string, quoted name or block comment is reported
as incomplete.

A line comment in copied SQL that starts its line with `-- sqlite-doctor:` would be read as a directive. An adapter
must not rewrite such lines by text alone, because the same text can sit inside a quoted name; the Rails capture
leaves the SQL as it is and marks the check incomplete instead.

## Why this exists

SQLite can't change most column definitions in place, so ORMs rebuild the table: copy the rows out, drop the
table, create it again, copy the rows back. Dropping the table also fires every `ON DELETE` action that points at
it. If foreign keys are on, children with `ON DELETE CASCADE` are deleted and children with `ON DELETE SET NULL`
lose their reference. Turning foreign keys off doesn't help inside a transaction, because SQLite ignores changes
to `PRAGMA foreign_keys` there.

In Rails 8.1.4, with foreign keys on and the default migration transaction, `change_column_null` or
`remove_column` on a parent table deletes its cascading children. Drizzle ORM 0.45.4 with Kit 0.31.11 does the
same when a column is made `NOT NULL`. In both, the migration reports success.

## What it reports

| Code | Meaning |
|---|---|
| `SQLD001` | A table is rebuilt while a table created earlier in the input, or given a column by `ALTER TABLE ... ADD COLUMN`, references it with `ON DELETE CASCADE`, `SET NULL` or `SET DEFAULT`. Reported unless the input turns foreign keys off before the drop, or drops that child table first. |
| `SQLD002` | `PRAGMA foreign_keys` is changed inside a transaction, where SQLite ignores the change. |
| `SQLD003` | An index or trigger created on a table before the rebuild is not created again afterwards. |
| `SQLD004` | The rebuilt table had a foreign key with `ON DELETE CASCADE`, `SET NULL` or `SET DEFAULT`, and the table that replaces it declares the same foreign key, on the same columns and to the same table, with another action. Deleting a row of the referenced table then does something else to the rows that point at it: with `NO ACTION` it can fail with a foreign key violation, at the end of the statement or, for a deferred constraint, at `COMMIT`, and with `RESTRICT` it fails at once. A replacement that leaves the foreign key out is not reported, since that is how one is dropped on purpose; an action changed on purpose is reported. From sqlite-doctor 0.5.0. |

To rebuild a table safely, follow SQLite's order:

1. `PRAGMA foreign_keys = OFF;` before `BEGIN`
2. `BEGIN;`, then the rebuild: create the new table under another name, copy the rows, drop the old table, and
   rename the new one. Don't rename the old table away first: SQLite points the references of other tables at
   the renamed table, and they break when it is dropped. Views and triggers on other tables that name the old
   table make the final rename fail. Save the definitions of those views, of views built on them and of triggers
   on any of them, drop them first, and create them again in dependency order before `COMMIT`.
3. `PRAGMA foreign_key_check;` and `ROLLBACK;` if it reports anything
4. `COMMIT;`
5. `PRAGMA foreign_keys = ON;` after `COMMIT`

For `SQLD003`, recreate the index or trigger after the rebuild, or drop it first if you meant to remove it. An
index on a plain column that the rebuilt table no longer has is not reported, because `remove_column` and
`remove_reference` drop that index on purpose. Expression indexes, and tables whose column list can't be read,
are still reported.

For `SQLD004`, declare the foreign key with its original `ON DELETE` action on the replacement table. If the
new action is intended, check what deleting a row of the referenced table now does; the finding stays for that
rebuild. Older binaries never report `SQLD004`, so including it in `FAIL_ON` or `--fail-on` has no effect on them;
pin the Action or the installed binary to 0.5.0 or newer. A rebuild where
`CREATE TABLE IF NOT EXISTS`, which may have done nothing, declares the original or the replacement is not checked
for `SQLD004`, nor is a foreign key that references its own table, one whose parent is renamed between the drop
and the step that puts the replacement in place, one whose parent columns are renamed, or one a `DROP COLUMN` may
have removed. Nor are inputs that attach a database, rebuilds of a table whose name a temp table has had, rebuilds
whose drop a rollback undid before the replacement took its place, a parent with more than one possible name, or a
foreign key that more than one declaration on either side could match. A parent named without a column list and
one with a column list are not taken for the same foreign key. Foreign keys are matched by column name, so a
rebuild that renames referencing columns only in the copy's column lists, and gives an old name to another
foreign key, can be reported against the wrong one.

Example that reports `SQLD003`, because SQLite drops `idx_users_email` together with `users`:

```sql
CREATE INDEX idx_users_email ON users(email);
CREATE TABLE __new_users(id INTEGER, email TEXT);
INSERT INTO __new_users SELECT id, email FROM users;
DROP TABLE users;
ALTER TABLE __new_users RENAME TO users;
```

## Rails

A migration file doesn't show the SQL that matters: ActiveRecord opens the transaction, sets `foreign_keys = OFF`
inside it (which does nothing), and rebuilds the table through a holding copy.

Add the gem and run the check:

```ruby
gem "sqlite_doctor", group: [:development, :test]
```

```bash
bin/rails sqlite_doctor:check
```

It needs the `sqlite-doctor` binary, 0.3.0 or newer, on `PATH` or named by `SQLITE_DOCTOR`. If the app itself fails
to start, Rails ends the command before the check runs, with its own exit code. It prints each finding
with the migration it came from. It exits `1` when something fails the check and `2` when the check is incomplete
or fails; otherwise it returns, so Rake tasks that depend on it still run. By default every finding fails the
check. From gem 0.5.0, `FAIL_ON=SQLD001,SQLD003,SQLD004,rows` fails it only on those codes and, for
`rows`, on a table that has fewer rows after migrating; that lets the `SQLD002` of the rebuilds Rails generates in
its default migration transaction pass, and catches a migration that deleted rows for a reason no finding names.
Row counts are compared by table name before and after all pending migrations: a table name absent after
migrating is ignored, a table renamed away counts as lost rows if a table with fewer rows takes its name, and a
deletion that inserts make up for passes. Set `FAIL_ON` on the step that runs the check, since other tools may
read a variable of that name. `OUTPUT=tmp/migration.sql` keeps the
captured SQL; `bin/rails sqlite_doctor:capture OUTPUT=...` only writes it. An app that migrates more than one
database in the current environment must name one with `DATABASE=<name>`; the others are not checked.

In CI the database is usually migrated already, so nothing is pending. Name the commit the change starts from
instead, from the GitHub event:

```yaml
- uses: actions/checkout@v4
  with:
    fetch-depth: 0
- uses: kholdrex/sqlite-doctor@v0.5.0
- run: bin/rails sqlite_doctor:check
  env:
    BASE: ${{ github.event.pull_request.base.sha || github.event.before }}
    FAIL_ON: SQLD001,SQLD003,SQLD004,rows
```

On a push that creates a branch, `before` is all zeros and the check fails with exit code `2`; run it on pull
requests or skip that case. With `BASE`, the database is built from the schema file (`db/schema.rb` or
`db/structure.sql`) at that commit, and exactly the migration files present there count as applied, so the pending
migrations are the ones the change adds, whatever their timestamps. The configured database is not used: the
check refuses to run if another connection pool in the app is open on it, and fails if it changes while migrating,
but a migration that connects to it on its own still writes to it.

That database has the schema but no rows, so the check covers what the migration SQL does, not data. It misses a
migration whose SQL depends on the rows it finds, and an index, trigger or view the schema file leaves out:
`db/schema.rb` keeps no triggers or views, so use `structure.sql` if you rely on them. For those cases run the
check without `BASE` on a copy of a database that has representative rows.

The check points ActiveRecord at a `VACUUM INTO` copy of the database and runs your pending migrations there. The
output holds the current schema, the `foreign_keys` setting and each statement SQLite ran for ActiveRecord on the
migrating connection, as the `sqlite3` driver traces it, with bound values written in (text up to its first NUL
character). That is what ran, not what ActiveRecord reported: for
`execute "PRAGMA defer_foreign_keys = ON; PRAGMA foreign_keys = OFF;"` the driver runs only the first statement, and
the capture holds only that one. SQL that a migration sends to another database or through a SQLite connection it
opens itself is not in it. Failed statements are kept as comments, and the capture is marked incomplete (exit code
`2`) when:

- a migration raised, or a statement failed;
- SQL ran on a second connection to the copy or on another database;
- SQL ran through the raw connection outside ActiveRecord or inside another statement (such as from a SQL
  function), except a `PRAGMA` that only reads, such as `encoding` or `table_info`;
- a statement left no trace, such as `EXPLAIN`, or after a migration replaced the driver's trace;
- SQLite ran a statement that is not in the SQL ActiveRecord reported;
- the SQL has a minus sign before a parameter (`-?`, `-:name`, `-@name`, `-$name`) and either a bound value
  is a negative number or the bound values can't be read, since the trace can't show such SQL faithfully;
- the migrating connection reconnected;
- copied SQL is not valid UTF-8 or has a line starting with `-- sqlite-doctor:`.

Tables that still exist but have fewer rows at the end are listed in the header. The `sqlite3` gem must be the
version your Rails needs (2.1 or newer for Rails 8); with another, the check exits with `2`.

Before migrating, it refuses to start when:

- another connection pool in the app uses the same database file, by path or by `file:` URI;
- `OUTPUT` names the database or any other database file the app configures or has a pool on (compared without
  case), or ends in `-wal`, `-shm` or `-journal`.

It writes `OUTPUT` only if nothing is there or it is a regular file holding an earlier capture. Anything else,
including an empty file, a symbolic link and a database a migration created at that path, is refused at the write.

Only the selected database is copied. A migration that writes through another pool, such as a queue or cache
database, changes that database for real, and so do other side effects such as HTTP calls or file writes. Run
those migrations against a disposable configuration. A new capture file is readable only by you; a replaced one
keeps its group and permissions, or becomes readable only by you if its group can't be kept. The capture can contain literal data from data migrations.

A migration that opens its own connection to the original database is not redirected, and it can change that
database. The task notices afterwards (`PRAGMA data_version`) and fails without writing a capture. A concurrent
`wal_checkpoint(TRUNCATE)` from another process trips the same check; run the task again.

Without Rails, run `ruby contrib/rails/lib/sqlite_doctor/capture.rb DATABASE MIGRATIONS_DIR OUTPUT` from a clone, with
the `activerecord` and `sqlite3` gems installed. The capture code is tested on ActiveRecord 7.1, 7.2 and 8.1.

## Drizzle

With better-sqlite3, Drizzle ORM 0.45 runs all pending migration files in one transaction, so a generated file
alone hides the problem: its `PRAGMA foreign_keys=OFF` looks effective. `sqlite-doctor-drizzle` runs the pending
migrations with the project's own `drizzle-orm` migrator on a copy of the database, records every statement the
connection executes, and checks that:

```bash
npm install --save-dev sqlite-doctor-drizzle
npx sqlite-doctor-drizzle --database sqlite.db
```

It needs the `sqlite-doctor` binary, 0.3.0 or newer, on `PATH` or named by `SQLITE_DOCTOR`, and `drizzle-orm`
0.45 with `better-sqlite3` in the project. Each finding names the migration file and line, for example
`--> drizzle/0001_name_required.sql:8`. It exits `1` when something fails the check and `2` when the check is
incomplete or fails. By default every finding fails it; from 0.2.0,
`--fail-on SQLD001,SQLD003,SQLD004,rows` works as `FAIL_ON` does for Rails and lets the `SQLD002` that Drizzle's generated
rebuilds get pass. The database file is only read;
`--output capture.sql` keeps the captured SQL.

In CI, name the commit the change starts from instead of a database. The database is then built by migrating an
empty one with the migration files at that commit. Drizzle 0.45 then runs the journal entries whose `when` is later
than the newest one it has run, so a migration the change adds with a `when` that is not later, for example from a
branch that was merged late, would never run; from 0.2.0 the check reports it and exits `2`:

```yaml
- uses: actions/checkout@v4
  with:
    fetch-depth: 0
- uses: kholdrex/sqlite-doctor@v0.5.0
- run: npx sqlite-doctor-drizzle --base "$BASE" --fail-on SQLD001,SQLD003,SQLD004,rows
  env:
    BASE: ${{ github.event.pull_request.base.sha || github.event.before }}
```

That database has the schema and only the rows those migrations insert, so the check can miss problems that
depend on data they do not insert. Other options: `--migrations <dir>` (default `drizzle`), `--table <name>` for a custom migrations table, and
`--foreign-keys off` if your migration script turns foreign keys off before calling `migrate()` (better-sqlite3
turns them on). `drizzle-kit migrate` uses `@libsql/client` instead when it is installed, and libsql runs the
migrations differently, so with `@libsql/client` in the project the check stops unless you pass
`--driver better-sqlite3` to confirm that better-sqlite3 runs them. Other drivers and Drizzle 1.0 are not supported.

## Other migration tools

Without an adapter, scan one input that matches what runs, for example in CI:

```yaml
- uses: kholdrex/sqlite-doctor@v0.5.0
- run: sqlite-doctor --format json migration-check.sql
```

where `migration-check.sql` holds:

1. The starting schema: `CREATE TABLE`, `CREATE INDEX` and `CREATE TRIGGER` statements, for example from
   `sqlite3 app.db .schema`.
2. The `PRAGMA foreign_keys` state of the connection that runs the migrations, such as `PRAGMA foreign_keys = ON;`
   (better-sqlite3 turns foreign keys on by default).
3. The statements the tool runs, in order, with its own transaction statements: Drizzle 0.45 on better-sqlite3 runs
   one `BEGIN;`, every pending migration file, one `COMMIT;`.

A migration file scanned on its own lacks the first two, so it can report nothing for a rebuild that deletes rows.
[Directives](#directives-for-migration-adapters) let the input say which file and line each statement came from.

## Results in the paper

The tool is evaluated in "Successful Migrations, Lost Data: Silent Preservation Failures in SQLite Table Rebuilds
Across Five ORMs". The paper used two builds, kept here as tags:

| Tag | Commit | Use in the paper |
|---|---|---|
| [`study-original`](https://github.com/kholdrex/sqlite-doctor/tree/study-original) | `a65e428` | The linter in the experiments. It knows the create, copy, drop, rename rebuild and `ON DELETE CASCADE`. |
| [`study-relint`](https://github.com/kholdrex/sqlite-doctor/tree/study-relint) | `2bf86dc` | A later build run on the same inputs. It adds the Rails rebuild and `SET NULL` and `SET DEFAULT` children. |

The [replication package](https://github.com/kholdrex/sqlite-migration-preservation/tree/v1.0.0#linter) has the build
commands, the hashes of both binaries, the inputs and the results. The READMEs at the two tags are historical: they
describe an early prototype, and the one at `study-relint` compares the tool with Atlas on inputs the paper does
not use. For usage read this README on `main`; for results read the package.

In the paper's matrix of schema operations, 178 cases lost data without an error and have a trace of the executed
SQL. Given the starting schema and that trace:

| Build | Named the affected dependent table, index or trigger |
|---|---|
| `study-original` | 29 of 178 |
| `study-relint` | 164 of 178 |

The rules of the later build were written with these results in view, so its row is not an independent test. It
named the affected dependent in all 48 Rails 8.1.4 cases. Leaving aside `SQLD002`, which fires on every Rails and
Drizzle rebuild, it warned on 25 of the 204 rebuilds that lost nothing: 19 that failed and were rolled back, and 6
Django migrations that remove a unique index on purpose. None of the 25 was a Rails rebuild. The package lists
each figure with its source file in `paper/numbers.md`; the later build's output is in
`results/relint-2026-11-01/relint.json`. `main` has changed since `study-relint`; the figures are for the tagged
builds.

## Limits

- It is a lexical scanner for one SQLite input. It does not run SQL, assumes every statement succeeds, and does
  not parse other SQL dialects.
- Include the starting schema. Tables, indexes and triggers from earlier migrations or the live database are
  invisible otherwise; the Rails task includes them for you.
- A reference counts from its `CREATE TABLE` or `ALTER TABLE ... ADD COLUMN` until the input drops that child table or the column that declares
  it, and follows both tables through `ALTER TABLE ... RENAME TO`. Rebuilding the child without the foreign key
  clears it the same way. A child created in a transaction that rolls back does not count; a drop that a
  `ROLLBACK` undoes before the parent rebuild does not clear it. When it can't tell whether a drop removed the
  child (a temp table used that name earlier, a rollback names no open savepoint), it keeps warning. After the referencing
  column is renamed, a later `DROP COLUMN` does not clear the reference, even if another rename gave the column
  its old name back.
- It recognises three rebuild shapes: create, copy, drop, rename (Drizzle, SQLite's documented procedure); copy
  out, drop, create again, copy back (Rails); and rename the table away, create it again under the old name, copy,
  drop the renamed table. The third is the order that SQLite's
  [`ALTER TABLE` page](https://www.sqlite.org/lang_altertable.html) warns against: the rename points the children's
  references at the new name, so the drop fires their `ON DELETE` actions and leaves the references on a table
  that is gone. A rebuild is evidence for a finding, not proof of harm: one inside a transaction that later rolls
  back is still reported.
- The copy is an `INSERT ... SELECT`, with or without a `WITH` clause, an `INSERT ... VALUES` that reads a table
  in a subquery, or a `CREATE TABLE ... AS SELECT`, which creates the table and copies into it in one statement.
  The tables the rows come from are the names that follow `FROM` and `JOIN`; a table named after a comma in a
  `FROM` list is not read. A replacement filled only with literal values reads no table, so dropping the original
  is not reported as a rebuild.
- `SQLD003` matches objects by schema and name, and an index or trigger stays with its table through a rename.
  Recreating an index under a different name still reports the old one as missing. Recreating it only after the table has been rebuilt again, or in a transaction that rolls back,
  does not count. A `DROP INDEX` or `DROP TRIGGER` that a `ROLLBACK` undoes does not count as removing it. An
  indexed column is followed through `ALTER TABLE ... RENAME COLUMN`; when the rebuild itself renames the column,
  a plain-column index on it counts as removed, so its loss is not reported. `CREATE TABLE ... AS SELECT` lists
  no columns, so an index is reported even when the query leaves its column out. Views are not checked
  because `DROP TABLE` does not drop them.
- Known gaps, where a rebuild that loses rows is not reported: an `INSERT INTO new AS alias ...` copy or a
  copy `FROM (old)` in parentheses; a second `CREATE TABLE` of the replacement that a savepoint rollback undoes,
  which hides the real replacement; a temp table that takes the name of a main-schema replacement or original
  during the rebuild; a trigger body that uses `end` as a column name; a
  rename while `legacy_alter_table` is on but never set in the input, which is assumed off; either table renamed to an intermediate name during the rebuild; and an
  unqualified `ALTER TABLE ... ADD COLUMN` after `ATTACH` or after a rolled-back `CREATE TEMP TABLE` of that
  name, which may be read as the wrong table. A `CREATE TABLE IF NOT EXISTS` for a table that already exists is
  still read as declaring its references, which can report a rebuild that loses nothing.

## Background

- [rails/rails#55866](https://github.com/rails/rails/issues/55866) reported the data loss;
  [#55907](https://github.com/rails/rails/pull/55907) fixed part of it. Rebuilds inside a transaction still lose
  rows on 8.1.4. On 26 November 2026 [#57128](https://github.com/rails/rails/pull/57128) and
  [#58709](https://github.com/rails/rails/pull/58709), which keep the cascades from firing, and
  [#56811](https://github.com/rails/rails/pull/56811), which recreates triggers, were open.
- [drizzle-team/drizzle-orm#4938](https://github.com/drizzle-team/drizzle-orm/issues/4938) and
  [#5782](https://github.com/drizzle-team/drizzle-orm/issues/5782) report the same cascade loss in Drizzle.
- [SQLite foreign keys](https://www.sqlite.org/foreignkeys.html): SQLite ignores changes to `PRAGMA foreign_keys`
  inside a transaction.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
sh tests/sqlite_outcomes.sh
cargo build
AR_VERSION=8.1.4 ruby contrib/rails/test/capture_test.rb
AR_VERSION=8.1.4 ruby contrib/rails/test/check_test.rb
AR_VERSION=8.1.4 ruby contrib/rails/test/railtie_test.rb
(cd contrib/drizzle && npm ci && npm test)
```

Each file under `tests/fixtures/sqlite` is a script for the `sqlite3` shell, and its first line records what
SQLite prints for it. `tests/sqlite_outcomes.sh` checks those lines against the `sqlite3` on your `PATH`.
