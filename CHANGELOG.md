# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0] - 2026-12-27

Adds `SQLD004`. The library API is unchanged from 0.4.0 apart from the new
`HazardId::DeleteActionChangedByRebuild` variant; `HazardId` is
`#[non_exhaustive]`, so matches on it already have a wildcard arm.

### Added

- `SQLD004`: the table that replaces a rebuilt one declares one of its
  foreign keys, on the same columns and to the same parent columns, with
  another `ON DELETE` action than the original's `CASCADE`, `SET NULL` or
  `SET DEFAULT`. Alembic's `batch_alter_table`, when it reflects an inline
  reference, and Django 6.0.9 with `CASCADE` turn the rebuilt table's own
  `ON DELETE CASCADE` into `NO ACTION`; the rows are kept, so row counts
  and `PRAGMA foreign_key_check` show nothing. Across the study's 5,103
  published matrix cells and 2,160 cells re-run on Alembic 1.20.1 and
  Django 6.1.4 and 6.0.9, `SQLD004` reports all 270 cases where `CASCADE`
  became `NO ACTION`, at the replacement's foreign key, and no other case;
  every other finding is unchanged.

## [0.4.0] - 2026-12-27

Fixes in the scanner found by a review: a crash, exponential time and
rebuilds it did not report. The library API is unchanged from 0.3.0.
Across 1,768 SQL inputs from the test fixtures, the study's harness and the
review's regression cases, the only finding 0.4.0 drops is for
`PRAGMA foreign_keys = 0.0`, which SQLite reads as off.

### Added

- `sqlite-doctor --version` (or `-V`) prints the version.

### Fixed

- Input that declares an index or trigger with `IF NOT EXISTS` many times
  under one name, dropping it in between, no longer takes exponential time:
  50 such pairs took longer than any CI timeout and now take milliseconds.
  The findings are unchanged.
- A command-line argument that is not valid UTF-8 is a usage error (exit
  code `2`) instead of a crash.
- Rebuilds that lose rows are reported when a `DROP COLUMN` of the
  referencing column was rolled back, when the referencing column was
  renamed before a column with its old name was dropped, when the child
  table was renamed after its referencing column, and when the dropped
  column may have belonged to a temp or attached table of the dependent's
  name.
- Columns that `ALTER TABLE ... ADD COLUMN` gives the replacement count
  when checking for lost indexes.
- `PRAGMA foreign_keys` values are read as SQLite reads them: numbers with
  a decimal point or an exponent, hexadecimal numbers, numbers above 255,
  and quoted values such as `'0.0'` or `'+1'`. `PRAGMA foreign_keys = 0.0`
  before a rebuild no longer reports a cascade SQLite does not run, and
  inside a transaction it is reported as ignored.

## Adapters

The Rails gem `sqlite_doctor` and the npm package `sqlite-doctor-drizzle` live
in `contrib/` and have their own version numbers. Both need the
`sqlite-doctor` binary 0.3.0 or newer.

### `sqlite_doctor` gem 0.5.0 - 2026-12-27

#### Added

- `FAIL_ON` for `bin/rails sqlite_doctor:check` chooses what fails the
  check: finding codes, and `rows` for a table that has fewer rows after
  migrating, as in `FAIL_ON=SQLD001,SQLD003,rows`. That list lets a rebuild
  whose only finding is `SQLD002`, which the rebuilds Rails generates inside
  its migration transaction get, pass, and fails a migration that deleted
  rows even when no finding explains why. Row counts are compared by table
  name before and after all pending migrations: a table name absent after
  migrating is ignored, a table renamed away counts as lost rows if a table with fewer
  rows takes its name, and a deletion that inserts make up for passes.
  Without `FAIL_ON`
  every finding fails the check and lost rows do not, as before.

#### Fixed

- The check exits `2` when the capture recorded a failed migration or an
  incomplete capture, even if the scanner's output says the check is
  complete, as can happen when two checks write the same `OUTPUT` file.

### `sqlite-doctor-drizzle` 0.2.0 - 2026-12-27

#### Added

- `--fail-on` chooses what fails the check, as `FAIL_ON` does in the gem:
  `--fail-on SQLD001,SQLD003,rows` lets the `SQLD002` of Drizzle's
  generated rebuilds pass and fails a migration that deleted rows. Given
  twice, it is a usage error.

#### Fixed

- `--base` makes the check incomplete (exit code `2`) when a migration file
  added since the base revision is skipped by the migrator because its
  journal `when` is not later than the newest one it has run, and names its
  journal tag and `when`. Such a file used to pass the check without being
  run.

### `sqlite_doctor` gem 0.4.3 - 2026-12-27

#### Fixed

- The capture records the statements SQLite ran for ActiveRecord, from the
  `sqlite3` driver's trace, instead of the SQL ActiveRecord reported. When
  one string held several statements, `execute` ran only the first, but the
  capture showed all of them: a migration that tried to turn foreign keys
  off with `execute "PRAGMA defer_foreign_keys = ON; PRAGMA foreign_keys = OFF;"`
  and then rebuilt a table passed the check while it deleted child rows. SQL
  sent through the migrating connection's driver outside ActiveRecord, other
  than a recognised read-only PRAGMA, and a statement that left no trace, now
  make the capture incomplete; SQL on a SQLite connection the migration opens
  itself is still not seen.

#### Changed

- The trace holds statements with their bound values filled in, so a capture
  kept with `OUTPUT` can hold more data than before. Run
  `bundle update sqlite_doctor` to move a lockfile off 0.4.2.

### `sqlite_doctor` gem 0.4.2 - 2026-11-28

#### Fixed

- Names the capture file next to each finding only when `OUTPUT` keeps it,
  as `sqlite-doctor-drizzle` 0.1.1 does.

### `sqlite-doctor-drizzle` 0.1.1 - 2026-11-28

#### Fixed

- Names the capture file next to each finding only when `--output` keeps
  it; it used to name the temporary file the check had already removed.

### `sqlite_doctor` gem 0.4.1 - 2026-11-28

#### Fixed

- Counts rows in the main schema, so a TEMP table a migration creates under
  the same name no longer hides rows lost on the copy, and `BASE` finds the
  schema and migration files when `GIT_LITERAL_PATHSPECS` or another
  pathspec setting is in the environment.

### `sqlite-doctor-drizzle` 0.1.0 - 2026-11-28

#### Added

- Checks pending Drizzle migrations: it runs them with the project's
  drizzle-orm 0.45 better-sqlite3 migrator on a copy of the database, or with
  `--base <git revision>` on a database migrated to the files at that
  revision, and reports each finding at its migration file and line.

### `sqlite_doctor` gem 0.4.0 - 2026-11-28

#### Added

- The Rails helper is available on RubyGems as `sqlite_doctor` (gemspec at
  the repository root, code in `contrib/rails/lib`). `bin/rails sqlite_doctor:check` captures the pending
  migrations, scans them with the `sqlite-doctor` binary, prints each finding
  with the migration it came from and exits `1` with findings or `2` when the
  check is incomplete or fails. `BASE=<git revision>` builds the database
  from the schema file and migration files at that revision, so CI needs no
  migrated database.
- Captures mark which migration ran each statement with
  `-- sqlite-doctor:migration` directives, and are incomplete when migration
  SQL runs on another database.
- `DATABASE=<name>` picks the database in an app that migrates several;
  without it such an app gets exit code `2`.

#### Changed

- Migration announcements are not printed during a capture, because they
  show SQL that can hold data.
- The capture code moved from `contrib/rails/sqlite_doctor_capture.rb` to
  `contrib/rails/lib/sqlite_doctor/capture.rb`, and its module from
  `SqliteDoctorCapture` to `SqliteDoctor::Capture`.

## [0.3.0] - 2026-11-28

Adds a contract for migration adapters and installable release archives.
The documented library API is unchanged from 0.2.0.

### Added

- Comment directives for migration adapters: `-- sqlite-doctor:file`,
  `migration` and `synthetic` say where the following lines came from, and
  `-- sqlite-doctor:incomplete` marks a check that did not see everything.
- JSON output: `location` and `related_location` on each finding, and
  top-level `complete` and `incomplete`. Existing fields are unchanged.
- Release archives for Linux x86_64 and macOS arm64 with SHA-256 checksums,
  built by `dist`, and a GitHub Action (`kholdrex/sqlite-doctor@v<version>`)
  that installs one after checking its checksum. Each release installs the
  archives through the Action and through `cargo binstall` on both platforms
  and runs smoke checks.
- The Rails capture marks itself incomplete (`-- sqlite-doctor:incomplete`)
  when a migration raised, a statement failed, SQL ran on a second
  connection to the copy, the migrating connection reconnected, or copied SQL
  has a line starting with `-- sqlite-doctor:`, so scanning a saved capture
  exits `2`.

### Changed

- Exit code `2` also means an incomplete check, including an unknown or
  malformed directive and input that ends inside a string, quoted name or
  block comment. The findings are still printed.

### Fixed

- A named parameter whose `(...)` suffix holds `/*`, a quote or `[` (legal in
  SQLite, such as `$p(/*)`) no longer hides the statements after it.
- The Rails capture puts each header note on one line, so a table name with
  a line break cannot turn the note into SQL.

## [0.3.0-rc.1] - 2026-11-28

Release candidate for 0.3.0, with the same changes. Its release run built
both archives and passed the smoke checks through the Action and
`cargo binstall` on Linux and macOS.

## [0.2.0] - 2026-11-28

First release on crates.io: `cargo install sqlite-doctor`. The command-line
tool and its JSON output are unchanged; the library API changed.

### Added

- `check_sql`, which scans SQL and returns its findings in one call.
- Crate documentation with an example.

### Changed

- `HazardId`, `RebuildKind`, `SchemaObjectKind` and `DeleteAction` are
  `#[non_exhaustive]`, so a later version can add a hazard or a variant
  without fields without a breaking change. Matches on them need a wildcard
  arm; use `HazardId::code` rather than an integer cast.
- `Finding` and the scan records (`RebuildSequence`, `SchemaObject`,
  `DroppedSchemaObject`, `DeleteActionReference`,
  `ForeignKeysPragmaInTransaction`) are `#[non_exhaustive]`: their fields can
  still be read, but code outside the crate cannot build them with a struct
  literal.
- `ScanReport` fields are private; the five that were public are read through
  methods of the same names, which return slices. `ScanReport` no longer
  implements `Default`: a report comes only from `scan_sql`.
- `HazardId::ALL` is a slice instead of a three-element array.
- `Finding::new` and `Finding::with_related_line` are no longer public.

## [0.1.0] - 2026-11-28

First public release. The tags `study-original` and `study-relint` mark earlier
builds used in the research paper; they are not releases.

### Added

- SQLD001: a table rebuild runs with foreign keys enforced, so dropping the old
  table fires `ON DELETE CASCADE`, `SET NULL` or `SET DEFAULT` on rows in other
  tables. Rebuilds are recognised when the new table is renamed into place, when
  the old table is renamed away first, and in the Rails recreate pattern, with
  quoted names, `WITH` clauses, `CREATE TABLE ... AS SELECT`, `VALUES`
  subqueries and rolled-back statements taken into account. Child references
  added with `ALTER TABLE ... ADD COLUMN ... REFERENCES` count too.
- SQLD002: `PRAGMA foreign_keys` changed inside a transaction, where SQLite
  ignores it.
- SQLD003: an index or trigger dropped with the old table is not created again.
- A suggested fix with each finding.
- Text and JSON output (`--format json`, version 1), reading from files or
  stdin. The README describes which JSON fields are stable.
- `contrib/rails`: runs pending ActiveRecord migrations against a copy of the
  database and writes the SQL they ran to one file for `sqlite-doctor`. Tested
  with ActiveRecord 7.1, 7.2 and 8.1.

### Known gaps

The "Known gaps" item under Limits in the README lists the inputs this
version does not read correctly.

[Unreleased]: https://github.com/kholdrex/sqlite-doctor/compare/v0.5.0...HEAD
[0.5.0]: https://github.com/kholdrex/sqlite-doctor/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/kholdrex/sqlite-doctor/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/kholdrex/sqlite-doctor/compare/v0.2.0...v0.3.0
[0.3.0-rc.1]: https://github.com/kholdrex/sqlite-doctor/compare/v0.2.0...v0.3.0-rc.1
[0.2.0]: https://github.com/kholdrex/sqlite-doctor/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/kholdrex/sqlite-doctor/releases/tag/v0.1.0
