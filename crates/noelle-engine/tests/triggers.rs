//! Trigger acceptance tests for S6 (C22).

use noelle_engine::catalog::{Catalog, KeyConstraint, Table, TableColumn, TriggerEvent};
use noelle_engine::{Engine, Session};
use noelle_types::{SqlType, SqlValue};

fn engine() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").unwrap();

    database.insert_table(
        Table::new(
            "dbo",
            "orders",
            vec![
                TableColumn::not_null("id", SqlType::Int),
                TableColumn::not_null("amount", SqlType::Int),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_orders", ["id"])),
    );
    database.insert_table(Table::new(
        "dbo",
        "order_audit",
        vec![
            TableColumn::not_null("id", SqlType::Int),
            TableColumn::not_null("amount", SqlType::Int),
            TableColumn::not_null("action", SqlType::VarChar { length: 10 }),
        ],
    ));

    Engine::with_catalog(catalog)
}

fn session() -> Session {
    Session::new("demo", "sa")
}

fn execute_ok(engine: &Engine, session: &mut Session, sql: &str) -> noelle_engine::BatchOutcome {
    let outcome = engine.execute(session, sql);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome
}

fn audit_rows(engine: &Engine, session: &mut Session) -> Vec<Vec<SqlValue>> {
    let outcome = execute_ok(
        engine,
        session,
        "SELECT id, amount, action FROM dbo.order_audit ORDER BY id, action",
    );
    assert_eq!(outcome.result_sets.len(), 1);
    outcome.result_sets[0].rows.clone()
}

fn trigger_count(engine: &Engine) -> usize {
    engine
        .catalog()
        .database("demo")
        .expect("demo database")
        .triggers()
        .count()
}

#[test]
fn after_insert_fires() {
    let engine = engine();
    let mut session = session();

    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_insert ON dbo.orders AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'insert' FROM inserted \
         END",
    );

    assert_eq!(trigger_count(&engine), 1);
    {
        let catalog = engine.catalog();
        let trigger = catalog
            .database("demo")
            .expect("demo database")
            .triggers()
            .next()
            .expect("the trigger is stored");
        assert_eq!(trigger.name, "trg_orders_insert");
        assert_eq!(trigger.table, "dbo.orders");
        assert!(trigger.listens_to(TriggerEvent::Insert));
        assert!(!trigger.listens_to(TriggerEvent::Update));
        assert!(!trigger.listens_to(TriggerEvent::Delete));
        assert_eq!(trigger.body.len(), 1);
    }

    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (7, 100)",
    );

    // One statement, one audit row, and `inserted` carried the inserted values.
    assert_eq!(
        audit_rows(&engine, &mut session),
        vec![vec![
            SqlValue::Int(7),
            SqlValue::Int(100),
            SqlValue::String("insert".to_owned())
        ]]
    );
}

#[test]
fn multi_row_insert_exposes_every_inserted_row() {
    let engine = engine();
    let mut session = session();

    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_insert ON dbo.orders AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'multi' FROM inserted \
         END",
    );

    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (8, 100), (9, 200)",
    );

    // The trigger fires once for the statement and `inserted` holds both of
    // its rows, as in SQL Server.
    let rows = audit_rows(&engine, &mut session);
    assert_eq!(rows.len(), 2, "one firing sees both rows: {rows:?}");
    assert!(
        rows.iter()
            .all(|row| row[2] == SqlValue::String("multi".to_owned())),
        "the audit rows came from the trigger: {rows:?}"
    );
}

#[test]
fn after_update_and_delete_fire() {
    let engine = engine();
    let mut session = session();

    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_update ON dbo.orders AFTER UPDATE AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'update' FROM inserted \
         END",
    );
    // `FOR` is the T-SQL synonym for `AFTER`.
    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_delete ON dbo.orders FOR DELETE AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'delete' FROM deleted \
         END",
    );
    assert_eq!(trigger_count(&engine), 2);

    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (7, 100)",
    );
    assert!(audit_rows(&engine, &mut session).is_empty());

    execute_ok(
        &engine,
        &mut session,
        "UPDATE dbo.orders SET amount = 150 WHERE id = 7",
    );
    // `inserted` exposes the new version of the row.
    assert_eq!(
        audit_rows(&engine, &mut session),
        vec![vec![
            SqlValue::Int(7),
            SqlValue::Int(150),
            SqlValue::String("update".to_owned())
        ]]
    );

    execute_ok(&engine, &mut session, "DELETE FROM dbo.orders WHERE id = 7");
    // `deleted` exposes the removed version of the row.
    assert_eq!(
        audit_rows(&engine, &mut session),
        vec![
            vec![
                SqlValue::Int(7),
                SqlValue::Int(150),
                SqlValue::String("delete".to_owned())
            ],
            vec![
                SqlValue::Int(7),
                SqlValue::Int(150),
                SqlValue::String("update".to_owned())
            ],
        ]
    );
}

#[test]
fn trigger_events_are_stored() {
    let engine = engine();
    let mut session = session();

    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_all ON dbo.orders AFTER INSERT, UPDATE, DELETE AS \
         BEGIN \
             SET NOCOUNT ON \
         END",
    );

    let catalog = engine.catalog();
    let trigger = catalog
        .database("demo")
        .expect("demo database")
        .triggers()
        .next()
        .expect("the trigger is stored");
    assert!(trigger.listens_to(TriggerEvent::Insert));
    assert!(trigger.listens_to(TriggerEvent::Update));
    assert!(trigger.listens_to(TriggerEvent::Delete));
}

#[test]
fn instead_of_insert_replaces_base_mutation() {
    let engine = engine();
    let mut session = session();

    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_instead ON dbo.orders INSTEAD OF INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'instead' FROM inserted \
         END",
    );
    assert_eq!(trigger_count(&engine), 1);

    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (7, 100)",
    );

    // The base INSERT is skipped and only the INSTEAD OF trigger body runs.
    let outcome = execute_ok(&engine, &mut session, "SELECT id FROM dbo.orders");
    assert!(outcome.result_sets[0].rows.is_empty());
    assert_eq!(
        audit_rows(&engine, &mut session),
        vec![vec![
            SqlValue::Int(7),
            SqlValue::Int(100),
            SqlValue::String("instead".to_owned()),
        ]]
    );
}

#[test]
fn nested_triggers_do_not_recurse() {
    let engine = engine();
    let mut session = session();

    // The trigger's own INSERT is the same table. With nested triggers off (the
    // default), it must not fire again, or the statement would never finish.
    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_chain ON dbo.orders AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.orders (id, amount) \
             SELECT id + 1000, amount FROM inserted \
         END",
    );

    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (7, 100)",
    );

    let outcome = execute_ok(
        &engine,
        &mut session,
        "SELECT id FROM dbo.orders ORDER BY id",
    );
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(7)], vec![SqlValue::Int(1007)]],
        "the first insert fired once; the nested insert must not fire again"
    );
}

#[test]
fn alter_trigger_replaces_the_body() {
    let engine = engine();
    let mut session = session();

    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_insert ON dbo.orders AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'first' FROM inserted \
         END",
    );
    execute_ok(
        &engine,
        &mut session,
        "ALTER TRIGGER trg_orders_insert ON dbo.orders AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) \
             SELECT id, amount, 'second' FROM inserted \
         END",
    );
    assert_eq!(
        trigger_count(&engine),
        1,
        "ALTER must replace, not duplicate"
    );

    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (7, 100)",
    );

    assert_eq!(
        audit_rows(&engine, &mut session),
        vec![vec![
            SqlValue::Int(7),
            SqlValue::Int(100),
            SqlValue::String("second".to_owned())
        ]]
    );
}

/// The external schema is private and untracked. This proof only runs when
/// `NOELLE_EXTERNAL_SCHEMA` points at it; the repository never names an object.
#[test]
fn external_schema_triggers_load() {
    let Ok(path) = std::env::var("NOELLE_EXTERNAL_SCHEMA") else {
        return;
    };
    let source = std::fs::read_to_string(path).expect("external schema is readable");
    let declarations = trigger_declaration_lines(&source);
    assert!(!declarations.is_empty());

    let engine = Engine::new();
    let report = engine.load_schema_lenient("demo", &source);
    let stored = trigger_count(&engine);

    let failures: Vec<&noelle_engine::schema::SchemaFailure> = report
        .failures
        .iter()
        .filter(|failure| declarations.contains(&failure.line))
        .collect();

    // A trigger body may use a construct another slice still owns (variable
    // assignment, `IN (subquery)`, table variables, …). Every declaration must
    // therefore either reach the catalog or be reported; none may be dropped
    // silently, and the trigger header itself must never be the failure.
    assert_eq!(
        stored + failures.len(),
        declarations.len(),
        "every CREATE TRIGGER declaration is either stored or reported"
    );
    assert!(
        stored >= 100,
        "only {stored} of {} triggers loaded: {failures:#?}",
        declarations.len()
    );
    for failure in &failures {
        assert!(
            !failure.message.contains("CREATE TRIGGER is missing")
                && !failure.message.contains("CREATE TRIGGER must be")
                && !failure.message.contains("CREATE TRIGGER requires"),
            "the trigger header failed to parse: Msg {}: {}",
            failure.number,
            failure.message
        );
    }
}

fn trigger_declaration_lines(source: &str) -> Vec<usize> {
    source
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let text = line.trim_start().to_ascii_uppercase();
            text.starts_with("CREATE TRIGGER")
                || text.starts_with("ALTER TRIGGER")
                || text.starts_with("CREATE OR ALTER TRIGGER")
        })
        .map(|(index, _)| index + 1)
        .collect()
}

#[test]
fn trigger_body_can_call_a_scalar_function() {
    // A helper such as `dbo.helper_now()` is called from trigger bodies,
    // which the statement evaluator runs.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.audit (id int NOT NULL, at datetime NOT NULL)
CREATE TABLE dbo.subject (id int NOT NULL)
GO
CREATE FUNCTION dbo.helper_now() RETURNS DATETIME AS BEGIN RETURN GETDATE() END
GO
CREATE TRIGGER trg_subject ON dbo.subject AFTER INSERT AS
BEGIN
    INSERT INTO dbo.audit (id, at) SELECT inserted.id, dbo.helper_now() FROM inserted
END
GO
INSERT INTO dbo.subject (id) VALUES (7)
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id, at FROM dbo.audit");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets[0].rows[0];
    assert_eq!(row[0], SqlValue::Int(7));
    assert!(matches!(row[1], SqlValue::DateTime(_)));
}

#[test]
fn rollback_restores_every_trigger_disabled_by_table() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let result = engine.execute(
        &mut session,
        "
        CREATE TABLE subject (id int);
        CREATE TABLE audit (id int);
        GO
        CREATE TRIGGER one ON subject AFTER INSERT AS INSERT INTO audit VALUES (1)
        GO
        CREATE TRIGGER two ON subject AFTER INSERT AS INSERT INTO audit VALUES (2)
        GO
        BEGIN TRAN;
        ALTER TABLE subject DISABLE TRIGGER ALL;
        ROLLBACK;
        INSERT INTO subject VALUES (1);
        SELECT id FROM audit ORDER BY id;",
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets[0].rows,
        [vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]]
    );
}

#[test]
fn disabled_trigger_does_not_fire_until_enabled() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.subject (id int NOT NULL)
CREATE TABLE dbo.audit (id int NOT NULL)
GO
CREATE TRIGGER trg_subject ON dbo.subject AFTER INSERT AS
BEGIN
    INSERT INTO dbo.audit (id) SELECT inserted.id FROM inserted
END
GO
DISABLE TRIGGER trg_subject ON dbo.subject
INSERT INTO dbo.subject (id) VALUES (1)
ENABLE TRIGGER trg_subject ON dbo.subject
INSERT INTO dbo.subject (id) VALUES (2)
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.audit");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    // Only the insert made while the trigger was enabled left an audit row.
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(2)]]);
}

#[test]
fn update_function_reports_assigned_columns() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.subject (id int NOT NULL, a int NULL, b int NULL)
CREATE TABLE dbo.audit (id int NOT NULL, touched_a bit NOT NULL, touched_b bit NOT NULL)
GO
CREATE TRIGGER trg_subject ON dbo.subject AFTER UPDATE AS
BEGIN
    INSERT INTO dbo.audit (id, touched_a, touched_b)
    SELECT inserted.id, UPDATE(a), UPDATE(b) FROM inserted
END
GO
INSERT INTO dbo.subject (id, a, b) VALUES (1, 0, 0)
UPDATE dbo.subject SET a = 1 WHERE id = 1
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT id, touched_a, touched_b FROM dbo.audit",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::Int(1),
            SqlValue::Bit(true),
            SqlValue::Bit(false),
        ]]
    );
}

#[test]
fn drop_trigger_uses_an_object_id_guard() {
    // Seed scripts recreate their triggers: `IF OBJECT_ID('trg', 'TR') IS NOT
    // NULL DROP TRIGGER trg`.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.subject (id int NOT NULL)
CREATE TABLE dbo.audit (id int NOT NULL)
GO
CREATE TRIGGER trg_subject ON dbo.subject AFTER INSERT AS
BEGIN
    INSERT INTO dbo.audit (id) SELECT inserted.id FROM inserted
END
GO
IF OBJECT_ID('trg_subject', 'TR') IS NOT NULL
    DROP TRIGGER trg_subject
INSERT INTO dbo.subject (id) VALUES (1)
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The trigger is gone, so nothing was audited.
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM dbo.audit");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(0));
    let outcome = engine.execute(&mut session, "SELECT OBJECT_ID('trg_subject') AS id");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Null);
}

#[test]
fn a_trigger_does_not_change_its_callers_variables() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    for sql in [
        "CREATE TABLE tv (id int PRIMARY KEY, n int)",
        "INSERT INTO tv VALUES (1, 0)",
        "CREATE TRIGGER tu_tv ON tv FOR UPDATE AS
         BEGIN
           DECLARE @x int
           SELECT @x = id + 100 FROM inserted
         END",
        "CREATE PROCEDURE p_tv AS
         BEGIN
           DECLARE @x int = 7
           UPDATE tv SET n = n + 1 WHERE id = 1
           SELECT @x
         END",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }
    let outcome = engine.execute(&mut session, "EXEC p_tv");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets.last().unwrap().rows[0][0],
        SqlValue::Int(7)
    );
}

#[test]
fn a_triggers_dml_fires_the_written_tables_triggers() {
    let engine = engine();
    let mut session = session();
    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_orders_to_audit ON dbo.orders AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) SELECT id, amount, 'order' FROM inserted \
         END",
    );
    execute_ok(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_audit_echo ON dbo.order_audit AFTER INSERT AS \
         BEGIN \
             INSERT INTO dbo.order_audit (id, amount, action) SELECT id + 1000, amount, 'nested' FROM inserted WHERE action = 'order' \
         END",
    );
    execute_ok(
        &engine,
        &mut session,
        "INSERT INTO dbo.orders (id, amount) VALUES (5, 10)",
    );
    let rows = audit_rows(&engine, &mut session);
    assert_eq!(rows.len(), 2, "the nested trigger fired once: {rows:?}");
}

#[test]
fn failed_trigger_rolls_back_keyed_appends_before_and_after_snapshot_capture() {
    for audit_key in ["PRIMARY KEY", ""] {
        let engine = Engine::new();
        let mut session = Session::new("master", "sa");
        for sql in [
            "CREATE TABLE events (id int PRIMARY KEY)",
            &format!("CREATE TABLE audit (id int {audit_key})"),
            "CREATE TRIGGER log_event ON events AFTER INSERT AS BEGIN
               INSERT INTO audit SELECT id FROM inserted;
               IF EXISTS (SELECT 1 FROM inserted WHERE id = 2) THROW 50000, 'rule', 1;
             END",
            "INSERT INTO events VALUES (1)",
        ] {
            let outcome = engine.execute(&mut session, sql);
            assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
        }
        let outcome = engine.execute(&mut session, "INSERT INTO events VALUES (2)");
        assert_eq!(outcome.error.map(|e| e.number), Some(50000));
        for table in ["events", "audit"] {
            let result = engine.execute(&mut session, &format!("SELECT id FROM {table}"));
            assert_eq!(result.result_sets[0].rows, [vec![SqlValue::Int(1)]]);
        }
    }
}

#[test]
fn a_throw_in_a_trigger_undoes_the_statement_that_fired_it() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    for sql in [
        "CREATE TABLE tt (id int PRIMARY KEY, v int)",
        "INSERT INTO tt VALUES (1, 1), (2, 1)",
        "CREATE TRIGGER tu_tt ON tt AFTER UPDATE AS
           IF EXISTS (SELECT 1 FROM inserted WHERE id = 2)
             THROW 50000, 'rule', 1;",
        "CREATE PROCEDURE p_tt AS
         BEGIN
           DECLARE @id int
           DECLARE c CURSOR LOCAL FORWARD_ONLY STATIC FOR SELECT id FROM tt ORDER BY id
           OPEN c
           FETCH NEXT FROM c INTO @id
           WHILE @@FETCH_STATUS = 0 BEGIN
             UPDATE tt SET v = 11 WHERE id = @id
             FETCH NEXT FROM c INTO @id
           END
           CLOSE c
           DEALLOCATE c
           SELECT 0
         END",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }
    let outcome = engine.execute(&mut session, "EXEC p_tt");
    assert_eq!(outcome.error.as_ref().map(|e| e.number), Some(50000));
    let outcome = engine.execute(&mut session, "SELECT id, v FROM tt ORDER BY id");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(11)],
            vec![SqlValue::Int(2), SqlValue::Int(1)],
        ]
    );

    // In an open transaction the trigger's THROW rolls back all of it.
    let outcome = engine.execute(
        &mut session,
        "BEGIN TRAN; UPDATE tt SET v = 22 WHERE id = 1; UPDATE tt SET v = 22 WHERE id = 2;",
    );
    assert_eq!(outcome.error.as_ref().map(|e| e.number), Some(50000));
    let outcome = engine.execute(&mut session, "SELECT v, @@TRANCOUNT FROM tt WHERE id = 1");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(11), SqlValue::Int(0)]]
    );
}

#[test]
fn a_raiserror_in_a_trigger_keeps_the_statement_that_fired_it() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    for sql in [
        "CREATE TABLE tr (id int PRIMARY KEY, v int)",
        "INSERT INTO tr VALUES (1, 1)",
        "CREATE TRIGGER tu_tr ON tr AFTER UPDATE AS RAISERROR('raise', 16, 1)",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }
    let outcome = engine.execute(&mut session, "UPDATE tr SET v = 11 WHERE id = 1");
    assert_eq!(outcome.error.as_ref().map(|e| e.number), Some(50000));
    let outcome = engine.execute(&mut session, "SELECT v, @@TRANCOUNT FROM tr");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(11), SqlValue::Int(0)]]
    );
}
