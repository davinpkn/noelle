//! Integration tests for `XACT_STATE()`, multi-statement scalar UDFs, and
//! sequences (`CREATE`/`ALTER`/`DROP SEQUENCE`, `NEXT VALUE FOR`, `sys.sequences`).

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn exec_ok(engine: &Engine, session: &mut Session, sql: &str) -> noelle_engine::BatchOutcome {
    let outcome = engine.execute(session, sql);
    assert!(
        outcome.error.is_none(),
        "unexpected error for `{sql}`: {:?}",
        outcome.error
    );
    outcome
}

// ---------------------------------------------------------------------------
// XACT_STATE() and doomed transactions
// ---------------------------------------------------------------------------

#[test]
fn xact_state_tracks_active_and_inactive_transactions() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    let out = exec_ok(&engine, &mut session, "SELECT XACT_STATE()");
    assert_eq!(out.result_sets[0].rows, vec![vec![SqlValue::SmallInt(0)]]);

    exec_ok(&engine, &mut session, "BEGIN TRAN");
    let out = exec_ok(&engine, &mut session, "SELECT XACT_STATE(), @@TRANCOUNT");
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::SmallInt(1), SqlValue::Int(1)]]
    );

    exec_ok(&engine, &mut session, "COMMIT TRAN");
    let out = exec_ok(&engine, &mut session, "SELECT XACT_STATE(), @@TRANCOUNT");
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::SmallInt(0), SqlValue::Int(0)]]
    );
}

#[test]
fn trigger_throw_in_try_dooms_explicit_transaction_until_batch_end_3998() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE TABLE dbo.items (id int PRIMARY KEY, v int)",
    );
    exec_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER dbo.trg_items_ins ON dbo.items AFTER INSERT AS
         BEGIN
             IF EXISTS (SELECT 1 FROM inserted WHERE v < 0)
                 THROW 50001, 'negative value', 1;
         END",
    );

    // Inside TRY with an explicit transaction, the trigger THROW dooms the tx.
    // The CATCH block still sees -1; at the end of the outermost batch SQL
    // Server rolls the transaction back and reports 3998.
    let out = engine.execute(
        &mut session,
        "DECLARE @state smallint, @tc int;
         BEGIN TRY
             BEGIN TRAN;
             INSERT INTO dbo.items VALUES (1, 10);
             INSERT INTO dbo.items VALUES (2, -5);
             COMMIT TRAN;
         END TRY
         BEGIN CATCH
             SET @state = XACT_STATE();
             SET @tc = @@TRANCOUNT;
         END CATCH;
         SELECT @state, @tc;",
    );
    assert_eq!(out.error.as_ref().map(|e| e.number), Some(3998));
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::SmallInt(-1), SqlValue::Int(1)]]
    );

    // The batch-end rollback already ended the transaction, so the next
    // request starts clean and the failed rows are gone.
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT XACT_STATE(), @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.items)",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::SmallInt(0),
            SqlValue::Int(0),
            SqlValue::Int(0),
        ]]
    );
}

#[test]
fn doomed_transaction_rejects_writes_but_allows_table_variables() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE TABLE dbo.items (id int PRIMARY KEY, v int)",
    );
    exec_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER dbo.trg_items_ins ON dbo.items AFTER INSERT AS
         BEGIN
             IF EXISTS (SELECT 1 FROM inserted WHERE v < 0)
                 THROW 50001, 'negative value', 1;
         END",
    );

    let out = engine.execute(
        &mut session,
        "DECLARE @t TABLE (x int);
         BEGIN TRY
             BEGIN TRAN;
             INSERT INTO dbo.items VALUES (1, -1);
         END TRY
         BEGIN CATCH
             INSERT INTO @t VALUES (7);
             BEGIN TRY
                 INSERT INTO dbo.items VALUES (2, 2);
             END TRY
             BEGIN CATCH
                 SELECT ERROR_NUMBER() AS write_error,
                        (SELECT COUNT(*) FROM @t) AS table_rows;
             END CATCH;
         END CATCH;",
    );
    // A table variable is not transactional, but a base-table write in a
    // doomed transaction is Msg 3930. The batch-end rollback then reports 3998.
    assert_eq!(out.error.as_ref().map(|e| e.number), Some(3998));
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::Int(3930), SqlValue::Int(1)]]
    );
}

#[test]
fn dynamic_xact_abort_does_not_leak_to_the_next_request() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    assert!(
        engine
            .execute_dynamic_batch(&mut session, "SET XACT_ABORT ON")
            .error
            .is_none()
    );
    engine.begin_transaction(&mut session);
    let out = engine.execute_dynamic_batch(&mut session, "SELECT 1 / 0");
    assert_eq!(out.error.unwrap().number, 8134);
    assert_eq!(session.transaction_count, 1);
    engine.rollback_transaction(&mut session).unwrap();
}

#[test]
fn xact_abort_on_dooms_transaction_in_try_and_rolls_back_outside_try() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE TABLE dbo.pk_test (id int PRIMARY KEY)",
    );
    exec_ok(&engine, &mut session, "INSERT INTO dbo.pk_test VALUES (1)");

    // With XACT_ABORT ON inside TRY, a PK violation dooms the explicit tx.
    let out = exec_ok(
        &engine,
        &mut session,
        "SET XACT_ABORT ON;
         DECLARE @state smallint, @commit_err int = 0;
         BEGIN TRY
             BEGIN TRAN;
             INSERT INTO dbo.pk_test VALUES (2);
             INSERT INTO dbo.pk_test VALUES (1); -- Msg 2627
             COMMIT TRAN;
         END TRY
         BEGIN CATCH
             SET @state = XACT_STATE();
             BEGIN TRY
                 COMMIT TRAN;
             END TRY
             BEGIN CATCH
                 SET @commit_err = ERROR_NUMBER();
             END CATCH;
             IF XACT_STATE() = -1
                 ROLLBACK TRAN;
         END CATCH;
         SELECT @state, @commit_err, XACT_STATE(), (SELECT COUNT(*) FROM dbo.pk_test);",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::SmallInt(-1),
            SqlValue::Int(3930),
            SqlValue::SmallInt(0),
            SqlValue::Int(1),
        ]]
    );

    // With XACT_ABORT ON outside TRY, the error immediately rolls back.
    let err = engine.execute(
        &mut session,
        "BEGIN TRAN;
         INSERT INTO dbo.pk_test VALUES (3);
         INSERT INTO dbo.pk_test VALUES (1);",
    );
    assert_eq!(err.error.as_ref().map(|e| e.number), Some(2627));
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT XACT_STATE(), @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.pk_test)",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::SmallInt(0),
            SqlValue::Int(0),
            SqlValue::Int(1),
        ]]
    );

    // With XACT_ABORT OFF, a PK violation inside TRY keeps XACT_STATE() = 1.
    let out = exec_ok(
        &engine,
        &mut session,
        "SET XACT_ABORT OFF;
         DECLARE @state smallint;
         BEGIN TRY
             BEGIN TRAN;
             INSERT INTO dbo.pk_test VALUES (4);
             INSERT INTO dbo.pk_test VALUES (1);
         END TRY
         BEGIN CATCH
             SET @state = XACT_STATE();
             IF XACT_STATE() = 1
                 COMMIT TRAN;
         END CATCH;
         SELECT @state, XACT_STATE(), (SELECT COUNT(*) FROM dbo.pk_test);",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::SmallInt(1),
            SqlValue::SmallInt(0),
            SqlValue::Int(2),
        ]]
    );
}

// ---------------------------------------------------------------------------
// Multi-statement scalar UDFs
// ---------------------------------------------------------------------------

#[test]
fn multi_statement_scalar_udf_with_declare_if_while_and_select_assign() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE TABLE dbo.weights (id int PRIMARY KEY, w int);
         INSERT INTO dbo.weights VALUES (1, 10), (2, 25), (3, 5);",
    );

    exec_ok(
        &engine,
        &mut session,
        "CREATE FUNCTION dbo.sum_to(@n int) RETURNS int AS
         BEGIN
             DECLARE @acc int = 0;
             DECLARE @i int = 1;
             IF @n <= 0
                 RETURN 0;
             WHILE @i <= @n
             BEGIN
                 SET @acc = @acc + @i;
                 SET @i = @i + 1;
             END
             RETURN @acc;
         END",
    );

    exec_ok(
        &engine,
        &mut session,
        "CREATE FUNCTION dbo.weight_label(@id int) RETURNS varchar(10) AS
         BEGIN
             DECLARE @w int;
             SELECT @w = w FROM dbo.weights WHERE id = @id;
             IF @w IS NULL
                 RETURN 'missing';
             IF @w >= 20
                 RETURN 'heavy';
             RETURN 'light';
         END",
    );

    // Call in SELECT (query evaluator) and SET (procedural evaluator).
    let out = exec_ok(
        &engine,
        &mut session,
        "DECLARE @r int;
         SET @r = dbo.sum_to(5);
         SELECT @r, dbo.sum_to(0), dbo.sum_to(10),
                dbo.weight_label(1), dbo.weight_label(2), dbo.weight_label(99);",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::Int(15),
            SqlValue::Int(0),
            SqlValue::Int(55),
            SqlValue::String("light".to_owned()),
            SqlValue::String("heavy".to_owned()),
            SqlValue::String("missing".to_owned()),
        ]]
    );

    // Call per-row in a table query.
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT id, dbo.weight_label(id) FROM dbo.weights ORDER BY id",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::String("light".to_owned())],
            vec![SqlValue::Int(2), SqlValue::String("heavy".to_owned())],
            vec![SqlValue::Int(3), SqlValue::String("light".to_owned())],
        ]
    );
}

#[test]
fn scalar_udf_supports_recursion_and_nesting_and_enforces_limit_217() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE FUNCTION dbo.fact(@n int) RETURNS int AS
         BEGIN
             IF @n <= 1
                 RETURN 1;
             RETURN @n * dbo.fact(@n - 1);
         END",
    );

    exec_ok(
        &engine,
        &mut session,
        "CREATE FUNCTION dbo.fact_plus_one(@n int) RETURNS int AS
         BEGIN
             DECLARE @f int = dbo.fact(@n);
             RETURN @f + 1;
         END",
    );

    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT dbo.fact(5), dbo.fact_plus_one(5)",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::Int(120), SqlValue::Int(121)]]
    );

    // Exceeding the 32-level nesting limit returns SQL Server Msg 217.
    let err = engine.execute(&mut session, "SELECT dbo.fact(40)");
    assert_eq!(err.error.as_ref().map(|e| e.number), Some(217));
}

#[test]
fn scalar_udf_rejects_base_table_mutation_and_isolates_caller_variables() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE TABLE dbo.side_effect (id int PRIMARY KEY)",
    );
    exec_ok(
        &engine,
        &mut session,
        "CREATE FUNCTION dbo.bad_fn() RETURNS int AS
         BEGIN
             INSERT INTO dbo.side_effect VALUES (1);
             RETURN 1;
         END",
    );
    let err = engine.execute(&mut session, "SELECT dbo.bad_fn()");
    assert_eq!(err.error.as_ref().map(|e| e.number), Some(443));

    // Caller variable @x must not be modified by a UDF that declares/sets @x.
    exec_ok(
        &engine,
        &mut session,
        "CREATE FUNCTION dbo.local_var_fn(@a int) RETURNS int AS
         BEGIN
             DECLARE @x int = 999;
             SET @x = @x + @a;
             RETURN @x;
         END",
    );
    let out = exec_ok(
        &engine,
        &mut session,
        "DECLARE @x int = 42;
         DECLARE @res int = dbo.local_var_fn(1);
         SELECT @x, @res;",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::Int(42), SqlValue::Int(1000)]]
    );
}

// ---------------------------------------------------------------------------
// Sequences
// ---------------------------------------------------------------------------

#[test]
fn sequence_next_value_for_in_select_insert_update_set_and_default() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE SEQUENCE dbo.order_seq AS int START WITH 10 INCREMENT BY 5",
    );

    // SELECT and SET
    let out = exec_ok(
        &engine,
        &mut session,
        "DECLARE @a int;
         SET @a = NEXT VALUE FOR dbo.order_seq;
         SELECT @a, NEXT VALUE FOR dbo.order_seq;",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::Int(10), SqlValue::Int(15)]]
    );

    // DEFAULT (NEXT VALUE FOR ...) + INSERT VALUES + UPDATE
    exec_ok(
        &engine,
        &mut session,
        "CREATE TABLE dbo.orders (
             id int NOT NULL DEFAULT (NEXT VALUE FOR dbo.order_seq),
             label varchar(20) NOT NULL,
             rev int NULL
         )",
    );
    exec_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (label) VALUES ('first'), ('second')",
    );
    exec_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, label) VALUES (NEXT VALUE FOR dbo.order_seq, 'third')",
    );
    exec_ok(
        &engine,
        &mut session,
        "UPDATE dbo.orders SET rev = NEXT VALUE FOR dbo.order_seq WHERE label = 'first'",
    );

    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT id, label, rev FROM dbo.orders ORDER BY id",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![
            vec![
                SqlValue::Int(20),
                SqlValue::String("first".to_owned()),
                SqlValue::Int(35),
            ],
            vec![
                SqlValue::Int(25),
                SqlValue::String("second".to_owned()),
                SqlValue::Null,
            ],
            vec![
                SqlValue::Int(30),
                SqlValue::String("third".to_owned()),
                SqlValue::Null,
            ],
        ]
    );
}

#[test]
fn sequence_overflow_raises_11728_and_cycle_wraps_around() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    // Non-cycling ascending sequence: 1, 2, 3, then 11728.
    exec_ok(
        &engine,
        &mut session,
        "CREATE SEQUENCE dbo.bounded AS int START WITH 1 INCREMENT BY 1 MINVALUE 1 MAXVALUE 3 NO CYCLE",
    );
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT NEXT VALUE FOR dbo.bounded, NEXT VALUE FOR dbo.bounded, NEXT VALUE FOR dbo.bounded",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::Int(1), SqlValue::Int(2), SqlValue::Int(3),]]
    );
    let err = engine.execute(&mut session, "SELECT NEXT VALUE FOR dbo.bounded");
    assert_eq!(err.error.as_ref().map(|e| e.number), Some(11_728));

    // Cycling descending sequence: 3, 2, 1, 3, 2.
    exec_ok(
        &engine,
        &mut session,
        "CREATE SEQUENCE dbo.cycling AS smallint START WITH 3 INCREMENT BY -1 MINVALUE 1 MAXVALUE 3 CYCLE",
    );
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT NEXT VALUE FOR dbo.cycling, NEXT VALUE FOR dbo.cycling,
                NEXT VALUE FOR dbo.cycling, NEXT VALUE FOR dbo.cycling,
                NEXT VALUE FOR dbo.cycling",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::SmallInt(3),
            SqlValue::SmallInt(2),
            SqlValue::SmallInt(1),
            SqlValue::SmallInt(3),
            SqlValue::SmallInt(2),
        ]]
    );
}

#[test]
fn alter_sequence_restart_drop_and_sys_sequences_catalog() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE SEQUENCE dbo.counter START WITH 100 INCREMENT BY 10 MINVALUE 100 MAXVALUE 120 NO CYCLE",
    );

    exec_ok(
        &engine,
        &mut session,
        "SELECT NEXT VALUE FOR dbo.counter, NEXT VALUE FOR dbo.counter, NEXT VALUE FOR dbo.counter",
    );
    // Exhausted -> 11728
    let err = engine.execute(&mut session, "SELECT NEXT VALUE FOR dbo.counter");
    assert_eq!(err.error.as_ref().map(|e| e.number), Some(11_728));

    // sys.sequences reports metadata and is_exhausted = 1.
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT name, start_value, increment, minimum_value, maximum_value,
                is_cycling, current_value, is_exhausted,
                CASE WHEN object_id = OBJECT_ID('dbo.counter') THEN 1 ELSE 0 END
         FROM sys.sequences WHERE name = 'counter'",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![
            SqlValue::String("counter".to_owned()),
            SqlValue::BigInt(100),
            SqlValue::BigInt(10),
            SqlValue::BigInt(100),
            SqlValue::BigInt(120),
            SqlValue::Bit(false),
            SqlValue::BigInt(120),
            SqlValue::Bit(true),
            SqlValue::Int(1),
        ]]
    );

    // ALTER SEQUENCE RESTART WITH 105 and INCREMENT BY 5.
    exec_ok(
        &engine,
        &mut session,
        "ALTER SEQUENCE dbo.counter RESTART WITH 105 INCREMENT BY 5 MAXVALUE 200",
    );
    let out = exec_ok(
        &engine,
        &mut session,
        "SELECT NEXT VALUE FOR dbo.counter, NEXT VALUE FOR dbo.counter",
    );
    assert_eq!(
        out.result_sets[0].rows,
        vec![vec![SqlValue::BigInt(105), SqlValue::BigInt(110)]]
    );

    // ALTER SEQUENCE RESTART (without WITH) restarts from original start_value (100).
    exec_ok(&engine, &mut session, "ALTER SEQUENCE dbo.counter RESTART");
    let out = exec_ok(&engine, &mut session, "SELECT NEXT VALUE FOR dbo.counter");
    assert_eq!(out.result_sets[0].rows, vec![vec![SqlValue::BigInt(100)]]);

    // NEXT VALUE FOR is non-transactional: ROLLBACK does not rewind it.
    exec_ok(
        &engine,
        &mut session,
        "BEGIN TRAN;
         DECLARE @x bigint = NEXT VALUE FOR dbo.counter;
         ROLLBACK TRAN;",
    );
    let out = exec_ok(&engine, &mut session, "SELECT NEXT VALUE FOR dbo.counter");
    assert_eq!(out.result_sets[0].rows, vec![vec![SqlValue::BigInt(110)]]);

    // DROP SEQUENCE and DROP SEQUENCE IF EXISTS.
    exec_ok(&engine, &mut session, "DROP SEQUENCE dbo.counter");
    exec_ok(&engine, &mut session, "DROP SEQUENCE IF EXISTS dbo.counter");
    let err = engine.execute(&mut session, "DROP SEQUENCE dbo.counter");
    assert_eq!(err.error.as_ref().map(|e| e.number), Some(3701));
}

#[test]
fn drop_sequence_is_blocked_by_a_default_constraint() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    exec_ok(
        &engine,
        &mut session,
        "CREATE SEQUENCE dbo.s START WITH 1;
         CREATE TABLE dbo.t (id int DEFAULT (NEXT VALUE FOR dbo.s));",
    );
    let err = engine
        .execute(&mut session, "DROP SEQUENCE dbo.s")
        .error
        .expect("a referenced sequence must not be dropped");
    assert_eq!(err.number, 3729);

    // Dropping the table releases the dependency.
    exec_ok(
        &engine,
        &mut session,
        "DROP TABLE dbo.t; DROP SEQUENCE dbo.s",
    );
}
