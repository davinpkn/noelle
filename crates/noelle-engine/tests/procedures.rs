//! Procedure execution, control flow, error handling and cursors (C32-C37).
//!
//! Every procedure is written as SQL and parsed by the front end, so the tests
//! cover the parser and the interpreter together.

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn session() -> Session {
    Session::new("demo", "sa")
}

#[test]
fn exec_binds_named_parameter() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_echo
    @p int
AS
BEGIN
    SELECT @p AS bound, @p + 1 AS next_value
END
GO
EXEC dbo.p_echo @p = 41
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1, "{:?}", outcome.result_sets);
    let result = &outcome.result_sets[0];
    assert_eq!(result.columns[0].name, "bound");
    assert_eq!(result.rows[0][0], SqlValue::Int(41));
    assert_eq!(result.rows[0][1], SqlValue::Int(42));
}

#[test]
fn loop_control_flow() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_loop
AS
BEGIN
    DECLARE @i int = 0
    DECLARE @iterations int = 0
    WHILE @i < 10
    BEGIN
        SET @i = @i + 1
        IF @i = 3 CONTINUE
        IF @i = 8 BREAK
        SET @iterations = @iterations + 1
    END
    SELECT @i AS last_value, @iterations AS iterations
END
GO
EXEC dbo.p_loop
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1, "{:?}", outcome.result_sets);
    let row = &outcome.result_sets[0].rows[0];
    // 8 breaks the loop after 1, 2, 4, 5, 6 and 7 increment @iterations.
    assert_eq!(row[0], SqlValue::Int(8));
    assert_eq!(row[1], SqlValue::Int(6));
}

#[test]
fn try_catch_returns_error_message() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_catch
AS
BEGIN
    BEGIN TRY
        SELECT 1 / 0 AS boom
    END TRY
    BEGIN CATCH
        SELECT
            ERROR_MESSAGE() AS message,
            ERROR_NUMBER() AS number,
            ERROR_SEVERITY() AS severity,
            ERROR_STATE() AS state,
            ERROR_LINE() AS line
    END CATCH
END
GO
EXEC dbo.p_catch
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1, "{:?}", outcome.result_sets);
    let row = &outcome.result_sets[0].rows[0];
    assert_eq!(
        row[0],
        SqlValue::String("Divide by zero error encountered.".to_owned())
    );
    assert_eq!(row[1], SqlValue::Int(8134));
    assert_eq!(row[2], SqlValue::Int(16));
    assert_eq!(row[3], SqlValue::Int(1));
    assert_eq!(row[4], SqlValue::Int(1));
}

#[test]
fn raiserror_is_50000() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_raise
AS
BEGIN
    RAISERROR('text', 16, 1)
    SELECT 1 AS unreachable
END
GO
EXEC dbo.p_raise
",
    );

    let error = outcome.error.expect("RAISERROR must abort the procedure");
    assert_eq!(error.number, 50_000);
    assert_eq!(error.message, "text");
    assert_eq!(error.class, 16);
    assert_eq!(error.state, 1);
    assert!(
        outcome.result_sets.is_empty(),
        "the statement after RAISERROR must not run: {:?}",
        outcome.result_sets
    );
}

#[test]
fn cursor_fetch_status() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_cursor
AS
BEGIN
    DECLARE @value int
    DECLARE c_rows CURSOR LOCAL FAST_FORWARD FOR SELECT 42 AS value
    OPEN c_rows
    FETCH NEXT FROM c_rows INTO @value
    SELECT @@FETCH_STATUS AS first_status, @value AS first_value
    FETCH NEXT FROM c_rows INTO @value
    SELECT @@FETCH_STATUS AS second_status
    CLOSE c_rows
    DEALLOCATE c_rows
END
GO
EXEC dbo.p_cursor
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 2, "{:?}", outcome.result_sets);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(0));
    assert_eq!(outcome.result_sets[0].rows[0][1], SqlValue::Int(42));
    assert_eq!(outcome.result_sets[1].rows[0][0], SqlValue::Int(-1));

    // CLOSE is observable: reopening the closed cursor materialises it again
    // and the first FETCH returns the row once more.
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_reopen
AS
BEGIN
    DECLARE @value int
    DECLARE c_reopen CURSOR LOCAL FAST_FORWARD FOR SELECT 7 AS value
    OPEN c_reopen
    FETCH NEXT FROM c_reopen INTO @value
    CLOSE c_reopen
    OPEN c_reopen
    FETCH NEXT FROM c_reopen INTO @value
    SELECT @@FETCH_STATUS AS status, @value AS value
END
GO
EXEC dbo.p_reopen
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1, "{:?}", outcome.result_sets);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(0));
    assert_eq!(outcome.result_sets[0].rows[0][1], SqlValue::Int(7));

    // FETCH after CLOSE raises Msg 16917 ("Cursor is not open."). A no-op
    // CLOSE would return a row or -1 instead, so this assertion kills it.
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_fetch_closed
AS
BEGIN
    DECLARE @value int
    DECLARE c_closed CURSOR LOCAL FAST_FORWARD FOR SELECT 1 AS value
    OPEN c_closed
    FETCH NEXT FROM c_closed INTO @value
    CLOSE c_closed
    FETCH NEXT FROM c_closed INTO @value
END
GO
EXEC dbo.p_fetch_closed
",
    );
    let error = outcome
        .error
        .expect("FETCH after CLOSE must fail instead of returning a row");
    assert_eq!(error.number, 16_917, "{error:?}");
    assert!(error.message.contains("not open"), "{error:?}");

    // FETCH after DEALLOCATE raises Msg 16916 ("Cursor ... does not exist.").
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_fetch_deallocated
AS
BEGIN
    DECLARE @value int
    DECLARE c_fetched_gone CURSOR LOCAL FAST_FORWARD FOR SELECT 1 AS value
    OPEN c_fetched_gone
    DEALLOCATE c_fetched_gone
    FETCH NEXT FROM c_fetched_gone INTO @value
END
GO
EXEC dbo.p_fetch_deallocated
",
    );
    let error = outcome
        .error
        .expect("FETCH after DEALLOCATE must fail: the cursor is gone");
    assert_eq!(error.number, 16_916, "{error:?}");
    assert!(error.message.contains("does not exist"), "{error:?}");

    // OPEN after DEALLOCATE raises the same Msg 16916; a no-op DEALLOCATE
    // would let the OPEN succeed and re-run the query.
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_open_deallocated
AS
BEGIN
    DECLARE c_opened_gone CURSOR LOCAL FAST_FORWARD FOR SELECT 1 AS value
    OPEN c_opened_gone
    DEALLOCATE c_opened_gone
    OPEN c_opened_gone
END
GO
EXEC dbo.p_open_deallocated
",
    );
    let error = outcome
        .error
        .expect("OPEN after DEALLOCATE must fail: the cursor is gone");
    assert_eq!(error.number, 16_916, "{error:?}");
    assert!(error.message.contains("does not exist"), "{error:?}");
}

#[test]
fn output_parameter_is_returned() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_output
    @input int,
    @output int OUTPUT
AS
BEGIN
    SET @output = @input * 2
    RETURN 3
END
GO
DECLARE @result int
DECLARE @rc int
EXEC @rc = dbo.p_output @input = 21, @output = @result OUTPUT
SELECT @result AS result, @rc AS rc
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1, "{:?}", outcome.result_sets);
    let row = &outcome.result_sets[0].rows[0];
    assert_eq!(row[0], SqlValue::Int(42));
    assert_eq!(row[1], SqlValue::Int(3));
    assert_eq!(outcome.return_status, Some(3));
}

#[test]
fn result_sets_keep_declaration_order() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_two_sets
AS
BEGIN
    SELECT 1 AS first_set
    SELECT 2 AS second_set
END
GO
EXEC dbo.p_two_sets
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 2, "{:?}", outcome.result_sets);
    assert_eq!(outcome.result_sets[0].columns[0].name, "first_set");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    assert_eq!(outcome.result_sets[1].columns[0].name, "second_set");
    assert_eq!(outcome.result_sets[1].rows[0][0], SqlValue::Int(2));
}

#[test]
fn dynamic_output_returns_to_the_callers_variable() {
    let engine = Engine::new();
    let result = engine.execute(
        &mut session(),
        "
        CREATE TABLE seqs (id int);
        INSERT INTO seqs VALUES (1), (7);
        DECLARE @max int, @other int = 3, @unchanged int = 9;
        EXEC sp_executesql N'SELECT @m = ISNULL(MAX(id),0) FROM seqs',
            N'@m int OUTPUT', @m = @max OUTPUT;
        EXEC sp_executesql N'SET @x = @x + 1; SET @y = 0',
            N'@x int OUT, @y int OUTPUT', @other OUTPUT, @unchanged;
        SELECT @max, @other, @unchanged;",
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets.last().unwrap().rows,
        [vec![SqlValue::Int(7), SqlValue::Int(4), SqlValue::Int(9)]]
    );
}

#[test]
fn parameter_default_and_nested_sp_executesql() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_defaults
    @p int = 5
AS
BEGIN
    SELECT @p AS defaulted
    EXEC sp_executesql N'SELECT @inner + 1 AS inner_value', N'@inner int', @inner = @p
END
GO
EXEC dbo.p_defaults
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 2, "{:?}", outcome.result_sets);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(5));
    assert_eq!(outcome.result_sets[1].rows[0][0], SqlValue::Int(6));
}

#[test]
fn exec_dynamic_runs_a_batch() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
DECLARE @sql nvarchar(max) = N'SELECT 7 AS dynamic_value'
EXEC(@sql)
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1, "{:?}", outcome.result_sets);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(7));
}

#[test]
fn nested_procedure_error_is_catchable() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_boom
AS
BEGIN
    SELECT 1 AS before_error
    RAISERROR('boom', 16, 1)
    SELECT 2 AS unreachable
END
GO
CREATE PROCEDURE dbo.p_caller
AS
BEGIN
    BEGIN TRY
        EXEC dbo.p_boom
    END TRY
    BEGIN CATCH
        SELECT ERROR_MESSAGE() AS message
    END CATCH
END
GO
EXEC dbo.p_caller
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 2, "{:?}", outcome.result_sets);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    assert_eq!(
        outcome.result_sets[1].rows[0][0],
        SqlValue::String("boom".to_owned())
    );
}

#[test]
fn application_locks_are_granted() {
    // Kysely's migrator takes a session-level application lock before creating
    // its tables. The simulator has a single writer, so the lock is always
    // granted and the return code is 0.
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
DECLARE @rc int
EXEC @rc = sp_getapplock @DbPrincipal = 'public', @Resource = 'migration_lock',
     @LockMode = 'Exclusive', @LockOwner = 'Session'
SELECT @rc AS rc
EXEC sp_releaseapplock @DbPrincipal = 'public', @Resource = 'migration_lock',
     @LockOwner = 'Session'
",
    );

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = outcome.result_sets.first().expect("the return code");
    assert_eq!(result.rows[0][0], SqlValue::Int(0));
    assert_eq!(outcome.return_status, Some(0));
}

#[test]
fn scalar_function_returning_getdate_is_callable() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE FUNCTION dbo.helper_now() RETURNS DATETIME AS BEGIN RETURN GETDATE() END
GO
SELECT dbo.helper_now() AS now_value",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let value = &outcome.result_sets[0].rows[0][0];
    assert!(
        matches!(value, SqlValue::DateTime(_)),
        "expected a datetime, found {value:?}"
    );
}

#[test]
fn scalar_function_binds_its_parameters() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE FUNCTION dbo.pick(@a int, @b int) RETURNS int AS BEGIN RETURN @a + @b END
GO
SELECT dbo.pick(2, 40) AS total",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(42));
}

#[test]
fn context_info_round_trips() {
    // The corpus sets a marker in `CONTEXT_INFO` and its log triggers return
    // early when they see it, so the value has to come back byte for byte.
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "SELECT CONTEXT_INFO() AS before
         DECLARE @contextinfo VARBINARY(128)
         SET @contextinfo = CAST(1 AS VARBINARY(128))
         SET CONTEXT_INFO @contextinfo
         SELECT CONTEXT_INFO() AS during
         IF CONTEXT_INFO() = CAST(1 AS VARBINARY(128)) SELECT 'matched' AS state",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Null);
    // `CAST(1 AS varbinary(128))` is the four big-endian bytes of the int.
    assert_eq!(
        outcome.result_sets[1].rows[0][0],
        SqlValue::Binary(vec![0, 0, 0, 1])
    );
    assert_eq!(
        outcome.result_sets[2].rows[0][0],
        SqlValue::String("matched".to_owned())
    );
}

#[test]
fn procedure_options_before_as_are_accepted() {
    // `WITH ENCRYPTION`, `WITH RECOMPILE` and `EXECUTE AS …` sit between the
    // parameter list and the body. None of them changes execution here, but
    // the parser must not mistake an option's `AS` for the body's.
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_encrypted
    @p int
WITH ENCRYPTION
AS
BEGIN
    SELECT @p + 1 AS answer
END
GO
CREATE PROCEDURE dbo.p_recompile
    @p int,
    @q int = 2
WITH RECOMPILE, ENCRYPTION
AS
BEGIN
    SELECT @p + @q AS answer
END
GO
CREATE PROCEDURE dbo.p_owner
    @p int
WITH EXECUTE AS OWNER
AS
BEGIN
    SELECT @p AS answer
END
GO
CREATE PROCEDURE dbo.p_caller
    @p int
EXECUTE AS CALLER
AS
BEGIN
    SELECT @p AS answer
END
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    for (call, expected) in [
        ("EXEC dbo.p_encrypted @p = 1", "2"),
        ("EXEC dbo.p_recompile @p = 1", "3"),
        ("EXEC dbo.p_owner @p = 4", "4"),
        ("EXEC dbo.p_caller @p = 5", "5"),
    ] {
        let outcome = engine.execute(&mut session, call);
        assert!(outcome.error.is_none(), "{call}: {:?}", outcome.error);
        assert_eq!(
            outcome.result_sets[0].rows[0][0].to_display_string(),
            expected,
            "{call}"
        );
    }
}

#[test]
fn insert_exec_accepts_a_dynamic_batch() {
    // `INSERT INTO @t EXEC (@sql)` is the dynamic form of INSERT … EXEC.
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        r"
DECLARE @t TABLE (id int NOT NULL)
INSERT INTO @t EXEC ('SELECT 41')
SELECT id FROM @t
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(41)]]);
}

#[test]
fn a_table_typed_variable_is_passed_to_a_readonly_parameter() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE p_tvp_total @a_rows table_rows_type READONLY AS BEGIN \
             SET NOCOUNT ON; SELECT COUNT(*) AS total, SUM(seq) AS sum_seq FROM @a_rows \
         END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "DECLARE @rows table_rows_type; \
         INSERT INTO @rows (seq) VALUES (1), (2), (3); \
         EXEC p_tvp_total @a_rows = @rows",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(3), SqlValue::Decimal(6.into())]]
    );
}

#[test]
fn procedure_stats_count_executions() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE p_counted AS BEGIN SET NOCOUNT ON; SELECT 1 AS value END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    for _ in 0..2 {
        let outcome = engine.execute(&mut session, "EXEC p_counted");
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let outcome = engine.execute(
        &mut session,
        "SELECT COALESCE(SUM(execution_count), 0) AS runs \
         FROM sys.dm_exec_procedure_stats \
         WHERE database_id = DB_ID() AND object_id = OBJECT_ID('p_counted')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0].to_display_string(), "2");
}

#[test]
fn a_procedure_is_renamed_and_rebuilt_from_its_parameters() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    for sql in [
        "CREATE TABLE calls (a char(1), b char(1))",
        "CREATE PROCEDURE p_target @a char(1), @b varchar(max), @c numeric(5,2) = 1 AS SELECT 1",
        "DECLARE @parameters nvarchar(max) = (
           SELECT STRING_AGG(CAST(p.name + ' ' + t.name +
             CASE
               WHEN t.name IN ('varchar', 'char') THEN '(' + IIF(p.max_length = -1, 'max', CAST(p.max_length AS varchar(10))) + ')'
               WHEN t.name IN ('numeric', 'decimal') THEN '(' + CAST(p.precision AS varchar(10)) + ',' + CAST(p.scale AS varchar(10)) + ')'
               ELSE ''
             END + ' = NULL' AS nvarchar(max)), ', ') WITHIN GROUP (ORDER BY p.parameter_id)
           FROM sys.parameters p
           JOIN sys.types t ON t.user_type_id = p.user_type_id
           WHERE p.object_id = OBJECT_ID('p_target'));
         EXEC sp_rename 'p_target', 'p_target_original';
         EXEC (N'CREATE PROCEDURE p_target ' + @parameters + N' AS INSERT calls VALUES (@a, ''x'')');",
        "EXEC p_target @a = 'S'",
        "EXEC p_target_original @a = 'S', @b = 'x'",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM calls WHERE a = 'S'");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
}

#[test]
fn assignments_convert_to_the_declared_type() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE p_width @c varchar(5) AS SELECT @c",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "DECLARE @a varchar(5) = '5BEDPRV', @b varchar(3), @i int;
         SET @b = 'abcdef';
         SELECT @i = 7.9;
         SELECT @a, @b, @i;
         EXEC p_width @c = '5BEDPRV'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows[0],
        vec![
            SqlValue::String("5BEDP".to_owned()),
            SqlValue::String("abc".to_owned()),
            SqlValue::Int(7),
        ]
    );
    assert_eq!(
        outcome.result_sets[1].rows[0][0],
        SqlValue::String("5BEDP".to_owned())
    );
}

#[test]
fn a_datetime_parameter_compares_as_its_rounded_value() {
    // '02:59:59.999' is 03:00:00.000 as a datetime, in comparisons too.
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE p_window @a datetime, @b datetime AS \
         SELECT CASE WHEN CAST('2031-04-14T03:00:00' AS datetime) BETWEEN @a AND @b THEN 1 ELSE 0 END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "DECLARE @x nvarchar(40) = N'2031-04-14T00:00:00.000Z', @y nvarchar(40) = N'2031-04-14T02:59:59.999Z'; \
         EXEC p_window @a = @x, @b = @y",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
}
