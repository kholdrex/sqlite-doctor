require "bundler/inline"

ar_version = ENV.fetch("AR_VERSION", "~> 8.1")
gemfile(ENV["CI"] == "true") do
  source "https://rubygems.org"
  gem "activerecord", ar_version
  gem "sqlite3", ar_version.start_with?("7.1") ? "~> 1.4" : ">= 2.1"
  gem "minitest", "~> 5.0"
end

require "minitest/autorun"
require "tmpdir"
require_relative "../lib/sqlite_doctor/capture"

ActiveRecord::Migration.verbose = false

class SecondaryRecord < ActiveRecord::Base
  self.abstract_class = true
end

class CaptureTest < Minitest::Test
  SCHEMA = <<~SQL.freeze
    CREATE TABLE tenants (id INTEGER PRIMARY KEY);
    CREATE TABLE parents (id INTEGER PRIMARY KEY, tenant_id INTEGER, name TEXT);
    CREATE TABLE children (id INTEGER PRIMARY KEY,
      parent_id INTEGER NOT NULL REFERENCES parents(id) ON DELETE CASCADE);
    CREATE INDEX idx_parents_name ON parents(name);
    INSERT INTO tenants VALUES (1);
    INSERT INTO parents VALUES (1, 1, 'a');
    INSERT INTO children VALUES (1, 1), (2, 1);
  SQL

  def setup
    @dir = Dir.mktmpdir("capture-test")
    @database = File.join(@dir, "app.sqlite3")
    SQLite3::Database.new(@database) { |db| db.execute_batch(SCHEMA) }
    @migrations = File.join(@dir, "migrate")
    Dir.mkdir(@migrations)
    @output = File.join(@dir, "capture.sql")
    ActiveRecord::Base.establish_connection(adapter: "sqlite3", database: @database)
  end

  def teardown
    ActiveRecord::Base.connection_handler.clear_all_connections!
    FileUtils.remove_entry(@dir)
  end

  def migration(body)
    File.write(File.join(@migrations, "20260101000001_change.rb"), <<~RUBY)
      class Change < ActiveRecord::Migration[7.1]
        def change
          #{body}
        end
      end
    RUBY
  end

  def capture
    SqliteDoctor::Capture.capture(
      config: { adapter: "sqlite3", database: @database },
      migrations_paths: @migrations,
      output: @output
    )
  end

  def original_digest
    Digest::SHA256.file(@database).hexdigest
  end

  def test_captures_schema_pragma_and_rebuild_without_touching_the_original
    migration("add_foreign_key :parents, :tenants, column: :tenant_id")
    before = original_digest

    result = capture
    sql = File.read(@output)

    assert_nil result[:error]
    refute_includes sql, "sqlite-doctor:incomplete"
    assert_equal before, original_digest
    assert_includes sql, "CREATE TABLE children"
    assert_includes sql, "PRAGMA foreign_keys = 1;"
    assert_match(/BEGIN.*TRANSACTION;/i, sql)
    assert_includes sql, 'DROP TABLE "parents";'
    assert_includes sql, "-- Observed on the copy: rows in children 2 -> 0"
    assert_equal ["children 2 -> 0"], result[:shrunk_tables]
  end

  def test_rows_are_counted_in_the_main_schema_not_a_temp_table_of_the_same_name
    migration(<<~RUBY)
      add_foreign_key :parents, :tenants, column: :tenant_id
      execute "CREATE TEMP TABLE children AS SELECT 1 AS id UNION ALL SELECT 2 UNION ALL SELECT 3"
    RUBY

    result = capture

    assert_equal ["children 2 -> 0"], result[:shrunk_tables]
  end

  def test_keeps_tables_whose_names_only_start_with_sqlite
    SQLite3::Database.new(@database) do |db|
      db.execute_batch(<<~SQL)
        CREATE TABLE sqliteX (id INTEGER PRIMARY KEY AUTOINCREMENT,
          parent_id INTEGER REFERENCES parents(id) ON DELETE CASCADE);
        INSERT INTO sqliteX (parent_id) VALUES (1);
      SQL
    end
    migration("add_foreign_key :parents, :tenants, column: :tenant_id")

    result = capture
    sql = File.read(@output)

    assert_includes sql, "CREATE TABLE sqliteX"
    refute_match(/^CREATE TABLE sqlite_sequence/, sql)
    assert_includes result[:shrunk_tables], "sqliteX 1 -> 0"
  end

  def test_restores_the_callers_connection
    migration("add_column :parents, :extra, :text")
    capture

    assert_equal File.realpath(@database), File.realpath(ActiveRecord::Base.connection_db_config.database)
    assert_equal 1, SqliteDoctor::Capture.base_connection.select_value("SELECT count(*) FROM parents")
  end

  def test_refuses_to_write_the_capture_over_the_database_or_its_side_files
    migration("add_column :parents, :extra, :text")
    before = original_digest

    [@database, "#{@database}-wal"].each do |target|
      error = assert_raises(ArgumentError) do
        SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                    migrations_paths: @migrations, output: target)
      end
      assert_match(/refusing to write/, error.message)
    end
    assert_equal before, original_digest
  end

  def test_refuses_to_write_the_capture_over_another_configured_database
    migration("add_column :parents, :extra, :text")
    queue = File.join(@dir, "queue.sqlite3")
    SQLite3::Database.new(queue) { |db| db.execute("CREATE TABLE jobs (id INTEGER PRIMARY KEY)") }
    queue_digest = Digest::SHA256.file(queue).hexdigest
    previous = ActiveRecord::Base.configurations
    ActiveRecord::Base.configurations = {
      "test" => { "primary" => { "adapter" => "sqlite3", "database" => @database },
                  "queue" => { "adapter" => "sqlite3", "database" => queue } }
    }

    ["#{queue}-wal", queue].each do |target|
      error = assert_raises(ArgumentError, target) do
        SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                    migrations_paths: @migrations, output: target)
      end
      assert_match(/refusing to write the capture (over|to) .*#{Regexp.escape(File.basename(target))}/,
                   error.message)
    end

    ActiveRecord::Base.configurations = previous
    SecondaryRecord.establish_connection(adapter: "sqlite3", database: queue)
    error = assert_raises(ArgumentError) do
      SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                  migrations_paths: @migrations, output: queue)
    end
    assert_match(/refusing to write/, error.message)
    assert_equal queue_digest, Digest::SHA256.file(queue).hexdigest
  ensure
    ActiveRecord::Base.configurations = previous if previous
    SecondaryRecord.remove_connection
  end

  def test_a_trailing_line_comment_does_not_swallow_the_semicolon
    migration(<<~RUBY)
      execute "CREATE TABLE staging (id INTEGER PRIMARY KEY) -- staging table"
      execute "INSERT INTO staging SELECT id FROM parents;  -- copy  "
    RUBY

    capture
    sql = File.read(@output)

    assert_includes sql, "CREATE TABLE staging (id INTEGER PRIMARY KEY) -- staging table\n/**/;\n"
    # SQLite traces a statement without the comment after its semicolon.
    assert_includes sql, "\nINSERT INTO staging SELECT id FROM parents;\n"
  end

  # The sqlite3 driver runs only the first statement of the string `execute`
  # gets, while the notification carries all of it.
  def test_records_the_statements_sqlite_ran_not_the_sql_activerecord_reported
    File.write(File.join(@migrations, "20260101000001_manual_rebuild.rb"), <<~RUBY)
      class ManualRebuild < ActiveRecord::Migration[7.1]
        disable_ddl_transaction!

        def up
          execute "PRAGMA defer_foreign_keys = ON; PRAGMA foreign_keys = OFF;"
          pragma = +"PRAGMA legacy_alter_table = OFF"
          execute pragma
          pragma << "; PRAGMA foreign_keys = OFF"
          execute "BEGIN"
          execute "CREATE TABLE new_parents (id INTEGER PRIMARY KEY, tenant_id INTEGER, name TEXT NOT NULL)"
          execute "INSERT INTO new_parents SELECT * FROM parents"
          execute "DROP TABLE parents"
          execute "ALTER TABLE new_parents RENAME TO parents"
          execute "COMMIT"
        end
      end
    RUBY

    result = capture
    sql = File.read(@output)

    assert_equal ["children 2 -> 0"], result[:shrunk_tables]
    refute_includes sql, "sqlite-doctor:incomplete"
    assert_includes sql, "\nPRAGMA defer_foreign_keys = ON;\n"
    assert_includes sql, "\nPRAGMA legacy_alter_table = OFF;\n"
    refute_includes sql, "PRAGMA foreign_keys = OFF"
    assert_equal 1, sql.scan("DROP TABLE parents;").size
  end

  def test_sql_sent_through_the_raw_connection_marks_the_capture_incomplete
    migration('connection.raw_connection.execute("PRAGMA user_version = 7")')

    sql = File.read(capture[:output])

    assert_match(/^-- sqlite-doctor:incomplete SQL ran through the raw connection, outside ActiveRecord$/, sql)
    assert_includes sql, "\n-- ran outside ActiveRecord: PRAGMA user_version = 7\n"
  end

  def test_each_statement_of_a_batch_is_recorded_once_per_run
    migration(<<~RUBY)
      connection.truncate_tables("tenants", "children")
      connection.send(:execute_batch, ["INSERT INTO children (parent_id) VALUES (1)"] * 2)
    RUBY

    sql = File.read(capture[:output])

    refute_includes sql, "sqlite-doctor:incomplete"
    assert_match(/^DELETE FROM "tenants";$/, sql)
    assert_match(/^DELETE FROM "children";$/, sql)
    assert_equal 2, sql.scan(/^INSERT INTO children \(parent_id\) VALUES \(1\);?$/).size
  end

  def test_triggers_and_foreign_key_actions_are_not_recorded_as_statements
    migration(<<~RUBY)
      execute <<~SQL
        CREATE TRIGGER parents_deleted AFTER DELETE ON parents BEGIN
          UPDATE tenants
            SET id = id;
        END
      SQL
      execute "DELETE FROM parents WHERE id = 1"
      execute "-- TRIGGER notes\nSELECT 1"
    RUBY

    sql = File.read(capture[:output])

    refute_includes sql, "sqlite-doctor:incomplete"
    refute_includes sql, "-- UPDATE"
    refute_match(/^-- TRIGGER parents_deleted/, sql)
    assert_equal 1, sql.scan("DELETE FROM parents WHERE id = 1;").size
    assert_includes sql, "-- TRIGGER notes\nSELECT 1\n/**/;"
  end

  def test_a_trigger_name_with_a_line_break_marks_the_capture_incomplete
    migration(<<~'RUBY')
      execute %(CREATE TRIGGER "audit\nDROP TABLE children" AFTER DELETE ON parents BEGIN SELECT 1; END)
      execute "DELETE FROM parents WHERE id = 1"
    RUBY

    sql = File.read(capture[:output])

    assert_match(/^-- sqlite-doctor:incomplete SQLite ran a statement that is not in the SQL ActiveRecord reported$/, sql)
  end

  def test_a_statement_that_leaves_no_trace_marks_the_capture_incomplete
    migration('execute "EXPLAIN PRAGMA foreign_keys = OFF"')

    sql = File.read(capture[:output])

    assert_match(/^-- sqlite-doctor:incomplete a statement ActiveRecord ran left no trace/, sql)
  end

  def test_replacing_the_trace_marks_the_capture_incomplete
    migration(<<~RUBY)
      connection.instance_variable_get(:@raw_connection).trace { nil }
      add_foreign_key :parents, :tenants, column: :tenant_id
    RUBY

    sql = File.read(capture[:output])

    assert_match(/^-- sqlite-doctor:incomplete the migration replaced the driver's trace$/, sql)
  end

  def test_sql_the_trace_cannot_account_for_marks_the_capture_incomplete
    {
      'connection.raw_connection.prepare("PRAGMA foreign_keys = OFF").close' =>
        "SQL ran through the raw connection, outside ActiveRecord",
      'connection.raw_connection.execute("PRAGMA optimize")' =>
        "SQL ran through the raw connection, outside ActiveRecord",
      'connection.raw_connection.execute("PRAGMA foreign_keys(OFF)")' =>
        "SQL ran through the raw connection, outside ActiveRecord",
      <<~RUBY => "SQL ran through the raw connection, outside ActiveRecord",
        driver = connection.instance_variable_get(:@raw_connection)
        listener = Object.new
        listener.define_singleton_method(:start) do |_name, _id, payload|
          driver.prepare(payload[:sql]).close if payload[:cached]
        end
        listener.define_singleton_method(:finish) { |*| nil }
        subscriber = ActiveSupport::Notifications.subscribe("sql.active_record", listener)
        connection.cache { 2.times { connection.select_all("SELECT 1") } }
        ActiveSupport::Notifications.unsubscribe(subscriber)
      RUBY
      <<~RUBY => "SQL ran through the raw connection, outside ActiveRecord",
        driver = connection.instance_variable_get(:@raw_connection)
        listener = Object.new
        listener.define_singleton_method(:start) do |_name, _id, payload|
          next unless payload[:sql] == "SELECT 1"

          sql = +"PRAGMA foreign_keys = OFF"
          driver.prepare(sql).close
          sql.replace("SELECT 1")
        end
        listener.define_singleton_method(:finish) { |*| nil }
        subscriber = ActiveSupport::Notifications.subscribe("sql.active_record", listener)
        execute "SELECT 1"
        ActiveSupport::Notifications.unsubscribe(subscriber)
      RUBY
      <<~RUBY => "SQL ran through the raw connection, outside ActiveRecord",
        driver = connection.instance_variable_get(:@raw_connection)
        listener = Object.new
        listener.define_singleton_method(:start) { |*| driver.prepare("PRAGMA foreign_keys = OFF").close }
        listener.define_singleton_method(:finish) { |*| nil }
        subscriber = ActiveSupport::Notifications.subscribe("sql.active_record", listener)
        execute "SELECT 1"
        ActiveSupport::Notifications.unsubscribe(subscriber)
      RUBY
      'SQLite3::Statement.new(connection.raw_connection, "PRAGMA foreign_keys = OFF").close' =>
        "SQL ran through the raw connection, outside ActiveRecord",
      'connection.send(:execute_batch, ["SELECT 1", "EXPLAIN PRAGMA foreign_keys = OFF"])' =>
        "a statement of a batch left no trace, such as EXPLAIN",
      'connection.send(:execute_batch, ["SELECT 1", "/* reset */ EXPLAIN PRAGMA foreign_keys = OFF"])' =>
        "a statement of a batch left no trace, such as EXPLAIN",
      <<~RUBY => "SQL ran inside another statement",
        driver = connection.instance_variable_get(:@raw_connection)
        driver.create_function("pragma_off", 0) { |function| driver.execute("PRAGMA user_version = 7"); function.result = 0 }
        execute "SELECT pragma_off()"
      RUBY
      'exec_query("SELECT 5-?", "SQL", [ActiveRecord::Relation::QueryAttribute.new("n", -1, ActiveRecord::Type::Integer.new)])' =>
        "a bound value after a minus sign can turn traced SQL into a comment"
    }.each do |body, reason|
      migration(body)
      FileUtils.rm_f(@output)

      sql = File.read(capture[:output])

      assert_match(/^-- sqlite-doctor:incomplete #{Regexp.escape(reason)}$/, sql)
    end
  end

  def test_only_the_first_statement_of_an_execute_is_recorded_even_when_repeated
    migration('execute "DELETE FROM parents WHERE id = 1;" * 2')

    sql = File.read(capture[:output])

    refute_includes sql, "sqlite-doctor:incomplete"
    assert_equal 1, sql.scan("DELETE FROM parents WHERE id = 1;").size
  end

  def test_reading_sql_does_not_mark_the_capture_incomplete
    migration(<<~RUBY)
      connection.encoding
      connection.raw_connection.execute("PRAGMA table_info(parents)")
      exec_query("SELECT * FROM parents WHERE id = ? AND name GLOB 'a-?'", "SQL",
                 [ActiveRecord::Relation::QueryAttribute.new("id", 1, ActiveRecord::Type::Integer.new)])
      exec_query("SELECT count(*) FROM parents WHERE id-? > 0", "SQL",
                 [ActiveRecord::Relation::QueryAttribute.new("id", 1, ActiveRecord::Type::Integer.new)])
    RUBY

    sql = File.read(capture[:output])

    refute_includes sql, "sqlite-doctor:incomplete"
  end

  def test_sql_that_is_not_valid_utf8_is_written_and_marks_the_capture_incomplete
    migration('execute "SELECT 1 /*\\xFF*/".dup.force_encoding("UTF-8")')

    sql = File.read(capture[:output], encoding: Encoding::UTF_8)

    assert_match(/^-- sqlite-doctor:incomplete copied SQL is not valid UTF-8/, sql)
    assert sql.valid_encoding?
  end

  def test_text_that_is_not_ascii_is_kept
    migration('add_column :parents, :greeting, :text, default: "Привіт"')

    sql = File.read(capture[:output], encoding: Encoding::UTF_8)

    refute_includes sql, "sqlite-doctor:incomplete"
    assert_includes sql, "DEFAULT 'Привіт'"
  end

  def test_replaces_only_an_earlier_capture
    migration("add_column :parents, :extra, :text")
    other = File.join(@dir, "other.sqlite3")
    SQLite3::Database.new(other) { |db| db.execute("CREATE TABLE jobs (id INTEGER PRIMARY KEY)") }
    linked = File.join(@dir, "linked.sqlite3")
    File.symlink(other, linked)
    digest = Digest::SHA256.file(other).hexdigest

    [other, linked].each do |target|
      error = assert_raises(ArgumentError, target) do
        SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                    migrations_paths: @migrations, output: target)
      end
      assert_match(target == linked ? /symbolic link/ : /not an earlier capture/, error.message)
    end
    assert_equal digest, Digest::SHA256.file(other).hexdigest
    assert File.symlink?(linked)

    [File.join(@dir, "empty.sql"), File.join(@dir, "dangling.sql")].each_with_index do |target, index|
      index.zero? ? File.write(target, "") : File.symlink(File.join(@dir, "missing"), target)
      assert_raises(ArgumentError, target) do
        SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                    migrations_paths: @migrations, output: target)
      end
    end
    error = assert_raises(ArgumentError) do
      SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                  migrations_paths: @migrations,
                                  output: File.join(@dir, File.basename(@database).upcase))
    end
    assert_match(/refusing to write the capture over/, error.message)

    capture
    capture
    assert File.read(@output).start_with?(SqliteDoctor::Capture::CAPTURE_HEADER)
  end

  def test_refuses_a_database_a_migration_creates_at_the_output
    migration(<<~RUBY)
      SQLite3::Database.new(#{@output.inspect}) { |db| db.execute("CREATE TABLE jobs (id INTEGER)") }
    RUBY

    error = assert_raises(ArgumentError) { capture }
    assert_match(/not an earlier capture/, error.message)
    names = nil
    SQLite3::Database.new(@output) { |db| names = db.execute("SELECT name FROM sqlite_schema") }
    assert_equal [["jobs"]], names
  end

  def test_comments_cannot_join_statements
    migration(<<~RUBY)
      execute "-- failed: an earlier attempt\nCREATE TABLE staging (id INTEGER PRIMARY KEY) -- staging"
      execute "CREATE TABLE notes (id INTEGER PRIMARY KEY) /* notes"
      execute 'CREATE TABLE "stage/*" (id INTEGER PRIMARY KEY)'
    RUBY

    capture
    sql = File.read(@output)

    assert_includes sql, "CREATE TABLE staging (id INTEGER PRIMARY KEY) -- staging\n/**/;\n"
    assert_includes sql, "CREATE TABLE notes (id INTEGER PRIMARY KEY) /* notes\n/**/;\n"
    assert_includes sql, "CREATE TABLE \"stage/*\" (id INTEGER PRIMARY KEY)\n/**/;\n"
  end

  def test_a_capture_is_private_and_a_replaced_one_keeps_its_mode
    migration("add_column :parents, :extra, :text")

    capture
    assert_equal 0o600, File.stat(@output).mode & 0o777

    File.chmod(0o640, @output)
    capture
    assert_equal 0o640, File.stat(@output).mode & 0o777
  end

  def test_refuses_when_another_pool_uses_the_original
    migration("add_column :parents, :extra, :text")

    [@database, "file:#{@database}", "file://#{@database}?mode=rw",
     "file:#{@database}?mode=memory&mode=rw", "file:#{@database}?mode=memory&%6dode=rw",
     "file://localhost#{@database.gsub('t', '%74')}#fragment"].each do |database|
      SecondaryRecord.establish_connection(adapter: "sqlite3", database: database)

      error = assert_raises(RuntimeError, database) { capture }
      assert_match(/connection pool .* also uses/, error.message, database)
      refute File.exist?(@output), database
    end
  ensure
    SecondaryRecord.remove_connection
  end

  def test_refuses_a_pool_whose_uri_names_another_host
    SecondaryRecord.establish_connection(adapter: "sqlite3", database: "file://elsewhere#{@database}")
    migration("add_column :parents, :extra, :text")

    error = assert_raises(RuntimeError) { capture }
    assert_match(/cannot tell which file/, error.message)
    refute File.exist?(@output)
  ensure
    SecondaryRecord.remove_connection
  end

  def test_allows_pools_on_in_memory_and_other_databases
    migration("add_column :parents, :extra, :text")

    [":memory:", "file::memory:?cache=shared", "file:shared?mode=memory&cache=shared",
     "file:#{File.join(@dir, 'other.sqlite3')}"].each do |database|
      SecondaryRecord.establish_connection(adapter: "sqlite3", database: database)

      assert_nil capture[:error], database
    end
  ensure
    SecondaryRecord.remove_connection
  end

  def test_sql_sent_to_another_database_is_not_captured_and_marks_the_capture_incomplete
    SecondaryRecord.establish_connection(adapter: "sqlite3", database: File.join(@dir, "other.sqlite3"))
    migration(<<~RUBY)
      SecondaryRecord.connection_pool.with_connection do |connection|
        connection.transaction do
          connection.execute("CREATE TABLE elsewhere (id INTEGER)")
          connection.execute("PRAGMA foreign_keys = OFF")
        end
      end
      add_column :parents, :extra, :text
    RUBY

    result = capture
    sql = File.read(@output)

    assert_nil result[:error]
    assert_equal ["elsewhere"], SQLite3::Database.new(File.join(@dir, "other.sqlite3")) { |db|
      break db.execute("SELECT name FROM sqlite_schema").flatten
    }
    assert_includes sql, 'ALTER TABLE "parents" ADD "extra" text'
    refute_includes sql, "elsewhere"
    refute_includes sql, "PRAGMA foreign_keys = OFF"
    assert_match(/^-- sqlite-doctor:incomplete migration SQL ran on another database/, sql)
  ensure
    SecondaryRecord.remove_connection
  end

  def test_fails_when_a_migration_writes_the_original_through_its_own_connection
    migration(<<~RUBY)
      SQLite3::Database.new(#{@database.inspect}) { |db| db.execute("UPDATE parents SET name = 'changed'") }
      add_column :parents, :extra, :text
    RUBY

    error = assert_raises(RuntimeError) { capture }
    assert_match(/changed while migrating the copy/, error.message)
    refute File.exist?(@output)
  end

  def test_failed_statements_are_kept_as_comments
    migration(<<~RUBY)
      execute "INSERT INTO parents VALUES (2, 1, 'a')"
      execute "CREATE UNIQUE INDEX idx_unique_name ON parents(name)"
    RUBY

    result = capture
    sql = File.read(@output)

    refute_nil result[:error]
    assert_match(/^-- sqlite-doctor:incomplete the migration raised \S/, sql)
    assert_match(/^-- sqlite-doctor:incomplete 1 statement\(s\) failed/, sql)
    assert_equal 1, result[:failed]
    assert_includes sql, "-- failed: CREATE UNIQUE INDEX idx_unique_name ON parents(name)"
    refute_match(/^CREATE UNIQUE INDEX idx_unique_name/, sql)
  end

  def test_a_rescued_failure_marks_the_capture_incomplete
    migration(<<~RUBY)
      begin
        execute "INSERT INTO parents VALUES (1, 1, 'duplicate')"
      rescue ActiveRecord::StatementInvalid
        nil
      end
    RUBY

    result = capture
    sql = File.read(@output)

    assert_nil result[:error]
    assert_match(/^-- sqlite-doctor:incomplete 1 statement\(s\) failed/, sql)
  end

  def test_sql_from_a_second_connection_to_the_copy_marks_the_capture_incomplete
    migration(<<~RUBY)
      pool = ActiveRecord::Base.connection_pool
      other = pool.checkout
      begin
        other.execute("PRAGMA foreign_keys = OFF")
      ensure
        pool.checkin(other)
      end
    RUBY

    sql = File.read(capture[:output])

    assert_match(/^-- sqlite-doctor:incomplete migration SQL ran on a second connection/, sql)
    refute_includes sql, "PRAGMA foreign_keys = OFF"
  end

  def test_header_notes_stay_on_one_line
    SQLite3::Database.new(@database) do |db|
      db.execute_batch(%(CREATE TABLE "notes\narchive" (id INTEGER); INSERT INTO "notes\narchive" VALUES (1);))
    end
    migration(%(execute %(DELETE FROM "notes\\narchive")))

    sql = File.read(capture[:output])

    assert_includes sql, "-- Observed on the copy: rows in notes archive 1 -> 0"
    refute(sql.lines.any? { |line| line.start_with?("archive 1 -> 0") })
    refute_includes sql, "sqlite-doctor:incomplete"
  end

  def test_copied_sql_is_kept_byte_for_byte_and_a_reserved_line_marks_it_incomplete
    name = %("p\n-- sqlite-doctor:example")
    migration(<<~RUBY)
      execute %(CREATE TABLE #{name.gsub("\n", "\\n")} (id INTEGER PRIMARY KEY))
    RUBY

    sql = File.read(capture[:output])

    assert_includes sql, "CREATE TABLE #{name} (id INTEGER PRIMARY KEY)"
    assert_match(/^-- sqlite-doctor:incomplete copied SQL has a line that starts with/, sql)
  end

  def test_a_reconnect_while_migrating_marks_the_capture_incomplete
    migration("connection.reconnect!")

    sql = File.read(capture[:output])

    assert_match(/^-- sqlite-doctor:incomplete the migrating connection reconnected/, sql)
  end

  def test_migration_output_is_suppressed_and_labels_survive_fibers
    migration(<<~RUBY)
      execute "SELECT 'customer-literal-probe'"
      Fiber.new { add_foreign_key :parents, :tenants, column: :tenant_id }.resume
    RUBY
    ActiveRecord::Migration.verbose = true

    out, = capture_io { capture }
    sql = File.read(@output)

    refute_includes out, "customer-literal-probe"
    assert ActiveRecord::Migration.verbose
    refute_includes sql, "sqlite-doctor:synthetic ActiveRecord migrator\nCREATE TABLE"
    assert_match(%r{^-- sqlite-doctor:migration .*20260101000001_change\.rb$}, sql)
  ensure
    ActiveRecord::Migration.verbose = false
  end

  def test_the_migrator_hook_leaves_other_migrations_alone
    migration("add_column :parents, :extra, :text")
    capture
    plain = Class.new(ActiveRecord::Migration[7.1]) { def change; end }.new("plain", 1)
    ActiveRecord::Base.establish_connection(adapter: "sqlite3", database: ":memory:")
    pool = ActiveRecord::Base.connection_pool
    owner = pool.respond_to?(:schema_migration) ? pool : ActiveRecord::Base.connection
    ActiveRecord::Migrator.new(:up, [plain], owner.schema_migration, owner.internal_metadata).migrate
  end

  def test_refuses_to_replace_an_in_memory_connection
    ActiveRecord::Base.establish_connection(adapter: "sqlite3", database: ":memory:")
    migration("add_column :parents, :extra, :text")

    error = assert_raises(SqliteDoctor::Capture::Refused) { capture }
    assert_match(/in-memory database/, error.message)
  end

  def test_pending_migrations_are_listed_and_unknown_when_discovery_fails
    migration("add_column :parents, :extra, :text")
    assert_equal ["20260101000001_change.rb"], capture[:pending].map { |name| File.basename(name) }

    File.write(File.join(@migrations, "20260101000002_change.rb"), "class Change < ActiveRecord::Migration[7.1]; end")
    result = capture
    assert_nil result[:pending]
    refute_nil result[:error]
  end

  def test_sql_from_a_worker_thread_on_another_database_marks_the_capture_incomplete
    SecondaryRecord.establish_connection(adapter: "sqlite3", database: File.join(@dir, "other.sqlite3"))
    migration(<<~RUBY)
      Thread.new do
        SecondaryRecord.connection_pool.with_connection { |connection| connection.execute("CREATE TABLE elsewhere (id INTEGER)") }
      end.join
    RUBY

    capture

    assert_match(/^-- sqlite-doctor:incomplete migration SQL ran on another database/, File.read(@output))
  ensure
    SecondaryRecord.remove_connection
  end

  def test_the_copy_keeps_the_selected_database_name
    migration(%(raise "named \#{connection.pool.db_config.name}" unless connection.pool.db_config.name == "archive"))

    result = SqliteDoctor::Capture.capture(config: { adapter: "sqlite3", database: @database },
                                           migrations_paths: @migrations, output: @output,
                                           name: "archive", env_name: "production")

    assert_nil result[:error]
  end

  def test_never_follows_a_planted_staging_file
    migration("add_column :parents, :extra, :text")
    before = original_digest
    real_open = File.method(:open)
    planted = []
    File.singleton_class.send(:define_method, :open) do |path, *args, **kw, &block|
      if path.to_s.end_with?(".tmp") && planted.empty?
        planted << path
        File.symlink(File.expand_path(path.to_s.sub(/[^\/]+\z/, "app.sqlite3")), path)
      end
      real_open.call(path, *args, **kw, &block)
    end

    capture
    assert_equal before, original_digest
    assert_equal 1, planted.size
    assert File.symlink?(planted.first)
  ensure
    File.singleton_class.send(:define_method, :open, real_open)
  end

  def test_a_wal_checkpoint_while_migrating_is_not_a_change
    SQLite3::Database.new(@database) { |db| db.execute("PRAGMA journal_mode = WAL") }
    holder = SQLite3::Database.new(@database)
    holder.execute("INSERT INTO tenants VALUES (2)")
    migration("add_column :parents, :extra, :text")
    before = original_digest
    checkpoint = nil
    run_migrations = SqliteDoctor::Capture.method(:run_migrations)
    SqliteDoctor::Capture.define_singleton_method(:run_migrations) do |*arguments|
      checkpoint = holder.execute("PRAGMA wal_checkpoint(FULL)").first
      run_migrations.call(*arguments)
    end

    result = capture

    assert_nil result[:error]
    busy, _, checkpointed_frames = checkpoint
    assert_equal 0, busy
    assert_operator checkpointed_frames, :>, 0
    refute_equal before, original_digest
  ensure
    SqliteDoctor::Capture.define_singleton_method(:run_migrations, run_migrations)
    holder&.close
  end

  def test_leaves_activerecord_unconnected_when_it_started_unconnected
    ActiveRecord::Base.remove_connection
    migration("add_column :parents, :extra, :text")
    capture

    assert_raises(ActiveRecord::ConnectionNotEstablished) { ActiveRecord::Base.connection_db_config }
  end
end
