//! Integration tests for T-SQL `MERGE`.

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn setup() -> (Engine, Session) {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    if let Some(err) = engine
        .execute(
            &mut session,
            "CREATE TABLE dbo.items (
                id INT PRIMARY KEY,
                name NVARCHAR(50) NOT NULL,
                qty INT NOT NULL DEFAULT 0
            )",
        )
        .error
    {
        panic!("create items failed: {err}");
    }
    if let Some(err) = engine
        .execute(
            &mut session,
            "INSERT INTO dbo.items (id, name, qty) VALUES
                (1, N'apple', 10),
                (2, N'banana', 20),
                (3, N'cherry', 30)",
        )
        .error
    {
        panic!("seed items failed: {err}");
    }
    (engine, session)
}

#[test]
fn merge_matched_update_delete_and_not_matched_insert() {
    let (engine, mut session) = setup();
    let outcome = engine.execute(
        &mut session,
        "MERGE INTO dbo.items AS t
         USING (VALUES
             (1, N'apple-new', 15),
             (2, N'banana', 0),
             (4, N'date', 40)
         ) AS s (id, name, qty)
         ON t.id = s.id
         WHEN MATCHED AND s.qty = 0 THEN
             DELETE
         WHEN MATCHED THEN
             UPDATE SET t.name = s.name, t.qty = t.qty + s.qty
         WHEN NOT MATCHED BY TARGET THEN
             INSERT (id, name, qty) VALUES (s.id, s.name, s.qty);",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);
    assert_eq!(session.row_count, 3);

    let rows = engine
        .execute(
            &mut session,
            "SELECT id, name, qty FROM dbo.items ORDER BY id",
        )
        .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        rows,
        vec![
            vec![
                SqlValue::Int(1),
                SqlValue::String("apple-new".to_owned()),
                SqlValue::Int(25),
            ],
            vec![
                SqlValue::Int(3),
                SqlValue::String("cherry".to_owned()),
                SqlValue::Int(30),
            ],
            vec![
                SqlValue::Int(4),
                SqlValue::String("date".to_owned()),
                SqlValue::Int(40),
            ],
        ]
    );
}

#[test]
fn merge_not_matched_by_source_updates_and_deletes() {
    let (engine, mut session) = setup();
    let outcome = engine.execute(
        &mut session,
        "MERGE dbo.items t
         USING (VALUES (1, N'apple', 5)) AS s (id, name, qty)
         ON t.id = s.id
         WHEN MATCHED THEN
             UPDATE SET qty = s.qty
         WHEN NOT MATCHED BY SOURCE AND t.qty >= 30 THEN
             DELETE
         WHEN NOT MATCHED BY SOURCE THEN
             UPDATE SET name = N'archived', qty = 0;",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);
    assert_eq!(session.row_count, 3);

    let rows = engine
        .execute(
            &mut session,
            "SELECT id, name, qty FROM dbo.items ORDER BY id",
        )
        .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        rows,
        vec![
            vec![
                SqlValue::Int(1),
                SqlValue::String("apple".to_owned()),
                SqlValue::Int(5),
            ],
            vec![
                SqlValue::Int(2),
                SqlValue::String("archived".to_owned()),
                SqlValue::Int(0),
            ],
        ]
    );
}

#[test]
fn merge_output_action_inserted_and_deleted() {
    let (engine, mut session) = setup();
    let outcome = engine.execute(
        &mut session,
        "MERGE INTO dbo.items AS t
         USING (VALUES
             (1, N'apple2', 11),
             (2, N'banana', 0),
             (4, N'date', 44)
         ) AS s (id, name, qty)
         ON t.id = s.id
         WHEN MATCHED AND s.qty = 0 THEN DELETE
         WHEN MATCHED THEN UPDATE SET name = s.name, qty = s.qty
         WHEN NOT MATCHED THEN INSERT (id, name, qty) VALUES (s.id, s.name, s.qty)
         OUTPUT $action AS act, deleted.id AS del_id, inserted.id AS ins_id, deleted.name AS old_name, inserted.name AS new_name;",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        vec![
            SqlValue::String("UPDATE".to_owned()),
            SqlValue::Int(1),
            SqlValue::Int(1),
            SqlValue::String("apple".to_owned()),
            SqlValue::String("apple2".to_owned()),
        ]
    );
    assert_eq!(
        rows[1],
        vec![
            SqlValue::String("DELETE".to_owned()),
            SqlValue::Int(2),
            SqlValue::Null,
            SqlValue::String("banana".to_owned()),
            SqlValue::Null,
        ]
    );
    assert_eq!(
        rows[2],
        vec![
            SqlValue::String("INSERT".to_owned()),
            SqlValue::Null,
            SqlValue::Int(4),
            SqlValue::Null,
            SqlValue::String("date".to_owned()),
        ]
    );
}

#[test]
fn merge_output_wildcards_and_into_table_variable() {
    let (engine, mut session) = setup();
    let outcome = engine.execute(
        &mut session,
        "DECLARE @log TABLE (act NVARCHAR(10), old_id INT, new_id INT);
         MERGE INTO dbo.items AS t
         USING (VALUES (1, N'a', 1), (5, N'e', 5)) AS s (id, name, qty)
         ON t.id = s.id
         WHEN MATCHED THEN UPDATE SET name = s.name
         WHEN NOT MATCHED THEN INSERT (id, name, qty) VALUES (s.id, s.name, s.qty)
         WHEN NOT MATCHED BY SOURCE AND t.id = 3 THEN DELETE
         OUTPUT $action, deleted.id, inserted.id INTO @log;
         SELECT act, old_id, new_id FROM @log ORDER BY act;",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(
        rows,
        &vec![
            vec![
                SqlValue::String("DELETE".to_owned()),
                SqlValue::Int(3),
                SqlValue::Null,
            ],
            vec![
                SqlValue::String("INSERT".to_owned()),
                SqlValue::Null,
                SqlValue::Int(5),
            ],
            vec![
                SqlValue::String("UPDATE".to_owned()),
                SqlValue::Int(1),
                SqlValue::Int(1),
            ],
        ]
    );

    // Also verify `inserted.*, deleted.*` does not fail on INSERT/DELETE rows.
    let wild = engine.execute(
        &mut session,
        "MERGE INTO dbo.items AS t
         USING (VALUES (6, N'fig', 60)) AS s (id, name, qty)
         ON t.id = s.id
         WHEN NOT MATCHED THEN INSERT (id, name, qty) VALUES (s.id, s.name, s.qty)
         OUTPUT $action, inserted.*, deleted.*;",
    );
    assert!(
        wild.error.is_none(),
        "wildcard output failed: {:?}",
        wild.error
    );
    assert_eq!(
        wild.result_sets[0].rows[0],
        vec![
            SqlValue::String("INSERT".to_owned()),
            SqlValue::Int(6),
            SqlValue::String("fig".to_owned()),
            SqlValue::Int(60),
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Null,
        ]
    );
}

#[test]
fn merge_reversed_equality_keeps_all_targets_and_skips_null_keys() {
    let (engine, mut session) = setup();
    let result = engine.execute(
        &mut session,
        "
        CREATE TABLE matches (id int, qty int);
        INSERT INTO matches VALUES (1,0),(1,0),(NULL,0);
        MERGE INTO matches AS t USING dbo.items AS s ON s.id = t.id
        WHEN MATCHED THEN UPDATE SET qty = s.qty;
        SELECT qty FROM matches ORDER BY qty;",
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets[0].rows,
        [
            vec![SqlValue::Int(0)],
            vec![SqlValue::Int(10)],
            vec![SqlValue::Int(10)]
        ]
    );
}

#[test]
fn merge_duplicate_target_match_raises_8672_and_is_atomic() {
    let (engine, mut session) = setup();
    let outcome = engine.execute(
        &mut session,
        "MERGE INTO dbo.items AS t
         USING (VALUES
             (1, N'first', 100),
             (1, N'second', 200)
         ) AS s (id, name, qty)
         ON t.id = s.id
         WHEN MATCHED THEN
             UPDATE SET name = s.name, qty = s.qty;",
    );
    let err = outcome
        .error
        .expect("duplicate MERGE match must raise Msg 8672");
    assert_eq!(err.number, 8672, "unexpected error: {err}");

    // Target table must remain untouched.
    let rows = engine
        .execute(&mut session, "SELECT name, qty FROM dbo.items WHERE id = 1")
        .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        rows,
        vec![vec![
            SqlValue::String("apple".to_owned()),
            SqlValue::Int(10),
        ]]
    );
}

#[test]
fn merge_enforces_identity_constraints_triggers_and_rollback() {
    let (engine, mut session) = setup();
    if let Some(err) = engine
        .execute(
            &mut session,
            "CREATE TABLE dbo.orders (
                 id INT IDENTITY(1, 1) PRIMARY KEY,
                 code NVARCHAR(20) NOT NULL UNIQUE,
                 amount INT NOT NULL
             );
             CREATE TABLE dbo.audit (
                 kind NVARCHAR(10) NOT NULL,
                 code NVARCHAR(20) NOT NULL
             );",
        )
        .error
    {
        panic!("create tables failed: {err}");
    }
    for ddl in [
        "CREATE TRIGGER dbo.tr_orders_ins ON dbo.orders AFTER INSERT AS
         BEGIN
             INSERT INTO dbo.audit (kind, code) SELECT N'INS', code FROM inserted;
         END",
        "CREATE TRIGGER dbo.tr_orders_upd ON dbo.orders AFTER UPDATE AS
         BEGIN
             INSERT INTO dbo.audit (kind, code) SELECT N'UPD', code FROM inserted;
         END",
        "CREATE TRIGGER dbo.tr_orders_del ON dbo.orders AFTER DELETE AS
         BEGIN
             INSERT INTO dbo.audit (kind, code) SELECT N'DEL', code FROM deleted;
         END",
    ] {
        if let Some(err) = engine.execute(&mut session, ddl).error {
            panic!("create trigger failed: {err}");
        }
    }

    engine.execute(
        &mut session,
        "INSERT INTO dbo.orders (code, amount) VALUES (N'A', 10), (N'B', 20);",
    );
    engine.execute(&mut session, "DELETE FROM dbo.audit;");

    let outcome = engine.execute(
        &mut session,
        "BEGIN TRAN;
         MERGE INTO dbo.orders AS t
         USING (VALUES (N'A', 99), (N'C', 30)) AS s (code, amount)
         ON t.code = s.code
         WHEN MATCHED THEN UPDATE SET amount = s.amount
         WHEN NOT MATCHED THEN INSERT (code, amount) VALUES (s.code, s.amount)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;
         SELECT kind, code FROM dbo.audit ORDER BY kind;",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![
                SqlValue::String("DEL".to_owned()),
                SqlValue::String("B".to_owned()),
            ],
            vec![
                SqlValue::String("INS".to_owned()),
                SqlValue::String("C".to_owned()),
            ],
            vec![
                SqlValue::String("UPD".to_owned()),
                SqlValue::String("A".to_owned()),
            ],
        ]
    );

    // Roll back the transaction and verify original rows are restored.
    if let Some(err) = engine.execute(&mut session, "ROLLBACK TRAN;").error {
        panic!("rollback failed: {err}");
    }
    let rows = engine
        .execute(
            &mut session,
            "SELECT code, amount FROM dbo.orders ORDER BY code",
        )
        .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        rows,
        vec![
            vec![SqlValue::String("A".to_owned()), SqlValue::Int(10)],
            vec![SqlValue::String("B".to_owned()), SqlValue::Int(20)],
        ]
    );
}

#[test]
fn merge_with_cte_and_top() {
    let (engine, mut session) = setup();
    let outcome = engine.execute(
        &mut session,
        "WITH src AS (
             SELECT 1 AS id, N'updated' AS name, 99 AS qty
             UNION ALL
             SELECT 4 AS id, N'new1' AS name, 40 AS qty
             UNION ALL
             SELECT 5 AS id, N'new2' AS name, 50 AS qty
         )
         MERGE TOP (2) INTO dbo.items AS t
         USING src AS s
         ON t.id = s.id
         WHEN MATCHED THEN UPDATE SET name = s.name, qty = s.qty
         WHEN NOT MATCHED THEN INSERT (id, name, qty) VALUES (s.id, s.name, s.qty);",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);
    assert_eq!(session.row_count, 2);
}

#[test]
fn merge_enforces_check_constraints() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut session,
                "CREATE TABLE dbo.checked (
                     id INT PRIMARY KEY,
                     qty INT NOT NULL CONSTRAINT ck_checked_qty CHECK (qty > 0)
                 )",
            )
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO dbo.checked (id, qty) VALUES (1, 10)"
            )
            .error
            .is_none()
    );

    // A matched UPDATE that violates the CHECK is Msg 547.
    let update = engine.execute(
        &mut session,
        "MERGE INTO dbo.checked AS t
         USING (VALUES (1, 0)) AS s (id, qty)
         ON t.id = s.id
         WHEN MATCHED THEN UPDATE SET t.qty = s.qty;",
    );
    let err = update
        .error
        .unwrap_or_else(|| panic!("expected CHECK violation"));
    assert_eq!(err.number, 547);

    // A WHEN NOT MATCHED INSERT that violates it is also Msg 547.
    let insert = engine.execute(
        &mut session,
        "MERGE INTO dbo.checked AS t
         USING (VALUES (2, -5)) AS s (id, qty)
         ON t.id = s.id
         WHEN NOT MATCHED THEN INSERT (id, qty) VALUES (s.id, s.qty);",
    );
    let err = insert
        .error
        .unwrap_or_else(|| panic!("expected CHECK violation"));
    assert_eq!(err.number, 547);

    let rows = engine
        .execute(&mut session, "SELECT id, qty FROM dbo.checked ORDER BY id")
        .result_sets[0]
        .rows
        .clone();
    assert_eq!(rows, vec![vec![SqlValue::Int(1), SqlValue::Int(10)]]);
}

#[test]
fn merge_update_cascades_to_child_rows() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut session,
                "CREATE TABLE dbo.parent (id INT PRIMARY KEY);
                 CREATE TABLE dbo.child (
                     id INT PRIMARY KEY,
                     parent_id INT NOT NULL,
                     CONSTRAINT fk_child_parent FOREIGN KEY (parent_id)
                         REFERENCES dbo.parent (id) ON UPDATE CASCADE
                 );",
            )
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO dbo.parent (id) VALUES (1);
                 INSERT INTO dbo.child (id, parent_id) VALUES (10, 1);",
            )
            .error
            .is_none()
    );

    let outcome = engine.execute(
        &mut session,
        "MERGE INTO dbo.parent AS t
         USING (VALUES (1, 2)) AS s (old_id, new_id)
         ON t.id = s.old_id
         WHEN MATCHED THEN UPDATE SET t.id = s.new_id;",
    );
    assert!(outcome.error.is_none(), "merge failed: {:?}", outcome.error);

    let rows = engine
        .execute(
            &mut session,
            "SELECT parent_id FROM dbo.child WHERE id = 10",
        )
        .result_sets[0]
        .rows
        .clone();
    assert_eq!(rows, vec![vec![SqlValue::Int(2)]]);
}
