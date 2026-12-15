//! DML acceptance tests for S4 (C23-C27, C31).

use noelle_engine::catalog::{Catalog, ForeignKey, KeyConstraint, Table, TableColumn};
use noelle_engine::{Engine, Session};
use noelle_types::{SqlType, SqlValue};

fn engine() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").unwrap();

    database.insert_table(
        Table::new(
            "dbo",
            "teams",
            vec![
                TableColumn::not_null("id", SqlType::Int),
                TableColumn::not_null("name", SqlType::VarChar { length: 20 }),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_teams", ["id"])),
    );

    let mut users = Table::new(
        "dbo",
        "users",
        vec![
            TableColumn::not_null("id", SqlType::Int),
            TableColumn::not_null("email", SqlType::VarChar { length: 20 }),
            TableColumn::nullable("team_id", SqlType::Int),
        ],
    );
    users.primary_key = Some(KeyConstraint::new("PK_users", ["id"]));
    users.uniques = vec![KeyConstraint::new("UQ_users_email", ["email"])];
    users.foreign_keys = vec![ForeignKey::new(
        "FK_users_team",
        ["team_id"],
        "teams",
        ["id"],
    )];
    database.insert_table(users);

    database.insert_table(
        Table::new(
            "dbo",
            "accounts",
            vec![
                TableColumn::not_null("id", SqlType::Int),
                TableColumn::not_null("balance", SqlType::Int),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_accounts", ["id"])),
    );

    Engine::with_catalog(catalog)
}

fn session() -> Session {
    Session::new("demo", "sa")
}

fn scalar(engine: &Engine, session: &mut Session, sql: &str) -> SqlValue {
    let outcome = engine.execute(session, sql);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.result_sets[0].rows[0][0].clone()
}

fn seed_user(engine: &Engine, session: &mut Session) {
    let outcome = engine.execute(
        session,
        "INSERT INTO users (id, email, team_id) VALUES (1, 'old@example.com', NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}

#[test]
fn duplicate_key_is_2627() {
    let engine = engine();
    let mut session = session();
    seed_user(&engine, &mut session);

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO users (id, email) VALUES (1, 'other@example.com')",
    );
    let error = outcome.error.expect("duplicate primary key must fail");
    assert_eq!(error.number, 2627, "{}", error.message);
    assert!(
        error.message.contains("PK_users"),
        "constraint must be named: {}",
        error.message
    );

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO users (id, email) VALUES (2, 'old@example.com')",
    );
    let error = outcome.error.expect("duplicate unique key must fail");
    assert_eq!(error.number, 2627, "{}", error.message);
    assert!(
        error.message.contains("UQ_users_email"),
        "constraint must be named: {}",
        error.message
    );
}

#[test]
fn fk_violation_is_547() {
    let engine = engine();
    let mut session = session();
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO teams (id, name) VALUES (1, 'core')"
            )
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO users (id, email, team_id) VALUES (1, 'a@example.com', 1)",
            )
            .error
            .is_none()
    );

    let outcome = engine.execute(&mut session, "DELETE FROM teams WHERE id = 1");
    let error = outcome.error.expect("deleting a referenced team must fail");
    assert_eq!(error.number, 547, "{}", error.message);
    assert!(
        error.message.contains("FK_users_team"),
        "constraint must be named: {}",
        error.message
    );

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO users (id, email, team_id) VALUES (2, 'b@example.com', 99)",
    );
    let error = outcome.error.expect("a missing parent must fail");
    assert_eq!(error.number, 547, "{}", error.message);
    assert!(
        error.message.contains("FK_users_team"),
        "constraint must be named: {}",
        error.message
    );
}

#[test]
fn null_violation_is_515() {
    let engine = engine();
    let mut session = session();

    let outcome = engine.execute(&mut session, "INSERT INTO users (id) VALUES (1)");
    let error = outcome.error.expect("a missing NOT NULL value must fail");
    assert_eq!(error.number, 515, "{}", error.message);
    assert!(
        error.message.contains("email"),
        "column must be named: {}",
        error.message
    );
}

#[test]
fn truncation_is_8152() {
    let engine = engine();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO users (id, email) VALUES (1, 'this-address-is-far-too-long@example.com')",
    );
    let error = outcome.error.expect("an over-width string must fail");
    assert!(
        error.number == 8152 || error.number == 2628,
        "expected 8152 or 2628, got {}: {}",
        error.number,
        error.message
    );
    assert!(
        error.message.contains("email"),
        "column must be named: {}",
        error.message
    );
}

#[test]
fn failed_staged_writes_keep_earlier_rows_until_rollback() {
    let engine = engine();
    let mut session = session();
    let setup = engine.execute(
        &mut session,
        "
        CREATE TABLE batch_items (id int PRIMARY KEY, v int UNIQUE);
        INSERT INTO batch_items VALUES (1,10);
        BEGIN TRAN;
        INSERT INTO batch_items VALUES (2,20);",
    );
    assert!(setup.error.is_none(), "{:?}", setup.error);
    for sql in [
        "INSERT INTO batch_items VALUES (3,30),(4,20)",
        "UPDATE batch_items SET v=30",
    ] {
        assert_eq!(
            engine.execute(&mut session, sql).error.unwrap().number,
            2627
        );
        assert_eq!(
            scalar(&engine, &mut session, "SELECT SUM(v) FROM batch_items"),
            SqlValue::Int(30)
        );
    }
    engine.rollback_transaction(&mut session).unwrap();
    assert_eq!(
        scalar(&engine, &mut session, "SELECT SUM(v) FROM batch_items"),
        SqlValue::Int(10)
    );
}

#[test]
fn rollback_restores_row() {
    let engine = engine();
    let mut session = session();
    seed_user(&engine, &mut session);

    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    let outcome = engine.execute(
        &mut session,
        "UPDATE users SET email = 'changed@example.com' WHERE id = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        scalar(
            &engine,
            &mut session,
            "SELECT email FROM users WHERE id = 1"
        ),
        SqlValue::String("changed@example.com".to_owned())
    );

    assert!(engine.execute(&mut session, "ROLLBACK").error.is_none());
    assert_eq!(
        scalar(
            &engine,
            &mut session,
            "SELECT email FROM users WHERE id = 1"
        ),
        SqlValue::String("old@example.com".to_owned())
    );
    assert_eq!(
        scalar(&engine, &mut session, "SELECT @@TRANCOUNT"),
        SqlValue::Int(0)
    );
}

#[test]
fn trancount_nesting() {
    let engine = engine();
    let mut session = session();
    assert_eq!(
        scalar(&engine, &mut session, "SELECT @@TRANCOUNT"),
        SqlValue::Int(0)
    );

    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    assert_eq!(
        scalar(&engine, &mut session, "SELECT @@TRANCOUNT"),
        SqlValue::Int(1)
    );

    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    assert_eq!(
        scalar(&engine, &mut session, "SELECT @@TRANCOUNT"),
        SqlValue::Int(2)
    );

    assert!(engine.execute(&mut session, "COMMIT").error.is_none());
    assert_eq!(
        scalar(&engine, &mut session, "SELECT @@TRANCOUNT"),
        SqlValue::Int(1)
    );

    assert!(engine.execute(&mut session, "COMMIT").error.is_none());
    assert_eq!(
        scalar(&engine, &mut session, "SELECT @@TRANCOUNT"),
        SqlValue::Int(0)
    );
}

#[test]
fn insert_identity_and_output() {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    catalog.database_mut("demo").unwrap().insert_table(
        Table::new(
            "dbo",
            "items",
            vec![
                TableColumn::not_null("id", SqlType::Int).with_identity(
                    noelle_engine::ir::Identity {
                        seed: 1,
                        increment: 1,
                    },
                ),
                TableColumn::not_null("name", SqlType::VarChar { length: 20 }),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_items", ["id"])),
    );
    let engine = Engine::with_catalog(catalog);
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO items (name) OUTPUT INSERTED.id, INSERTED.name VALUES ('one')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    assert_eq!(
        outcome.result_sets[0].rows[0][1],
        SqlValue::String("one".to_owned())
    );

    let outcome = engine.execute(&mut session, "INSERT INTO items (name) VALUES ('two')");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        scalar(
            &engine,
            &mut session,
            "SELECT id FROM items WHERE name = 'two'"
        ),
        SqlValue::Int(2)
    );
}

#[test]
fn insert_fills_identity_and_defaults() {
    let engine = engine();
    let mut session = session();

    assert!(
        engine
            .execute(
                &mut session,
                "CREATE TABLE #defaults (
                    id int IDENTITY(10, 5) NOT NULL,
                    label varchar(10) NOT NULL DEFAULT 'none',
                    note varchar(10) NULL
                )",
            )
            .error
            .is_none()
    );

    let outcome = engine.execute(&mut session, "INSERT INTO #defaults DEFAULT VALUES");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO #defaults (label) VALUES ('given')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id, label, note FROM #defaults");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], SqlValue::Int(10));
    assert_eq!(rows[0][1], SqlValue::String("none".to_owned()));
    assert_eq!(rows[0][2], SqlValue::Null);
    assert_eq!(rows[1][0], SqlValue::Int(15));
    assert_eq!(rows[1][1], SqlValue::String("given".to_owned()));

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO #defaults (label) VALUES (DEFAULT)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &engine
        .execute(&mut session, "SELECT id, label FROM #defaults")
        .result_sets[0]
        .rows;
    assert_eq!(rows[2][0], SqlValue::Int(20));
    assert_eq!(rows[2][1], SqlValue::String("none".to_owned()));

    assert!(
        engine
            .execute(
                &mut session,
                "UPDATE #defaults SET label = DEFAULT WHERE id = 15"
            )
            .error
            .is_none()
    );
    let rows = &engine
        .execute(&mut session, "SELECT label FROM #defaults WHERE id = 15")
        .result_sets[0]
        .rows;
    assert_eq!(rows[0][0], SqlValue::String("none".to_owned()));
}

#[test]
fn update_and_delete_output_return_old_and_new_rows() {
    let engine = engine();
    let mut session = session();
    seed_user(&engine, &mut session);

    let outcome = engine.execute(
        &mut session,
        "UPDATE users SET email = 'new@example.com' OUTPUT DELETED.email, INSERTED.email WHERE id = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    assert_eq!(
        result.rows[0][0],
        SqlValue::String("old@example.com".to_owned())
    );
    assert_eq!(
        result.rows[0][1],
        SqlValue::String("new@example.com".to_owned())
    );

    let outcome = engine.execute(
        &mut session,
        "DELETE FROM users OUTPUT DELETED.id WHERE id = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
}

#[test]
fn create_table_with_two_part_name_is_queryable() {
    let engine = engine();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.widgets (
            id int IDENTITY(1, 1) NOT NULL,
            name varchar(10) NOT NULL,
            CONSTRAINT PK_widgets PRIMARY KEY (id)
        )",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.widgets (name) VALUES ('first')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id, name FROM dbo.widgets");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    assert_eq!(
        outcome.result_sets[0].rows[0][1],
        SqlValue::String("first".to_owned())
    );

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.widgets (name) VALUES ('second')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.widgets");
    assert_eq!(outcome.result_sets[0].rows[1][0], SqlValue::Int(2));
}

#[test]
fn truncate_clears_rows_and_resets_identity() {
    let engine = engine();
    let mut session = session();
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO accounts (id, balance) VALUES (1, 10)"
            )
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "TRUNCATE TABLE accounts")
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut session, "SELECT id FROM accounts");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.result_sets[0].rows.is_empty());
}

#[test]
fn update_assigns_a_case_and_like_predicate() {
    // The statement evaluator delegates `CASE`/`LIKE` to the relational one,
    // so a migration that rewrites a JSON column through `CASE` works.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.tenant (id int NOT NULL, flags varchar(40) NOT NULL) \
         INSERT INTO dbo.tenant (id, flags) VALUES (1, '{\"A\":false}'), (2, '{\"B\":false}')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "UPDATE dbo.tenant \
         SET flags = CONCAT('{\"A\":', \
             CASE WHEN flags LIKE '%\"A\"%' THEN 'true' ELSE 'false' END, '}') \
         WHERE flags = '{\"A\":false}'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id, flags FROM dbo.tenant ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(i32, String)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::Int(id), SqlValue::String(flags)) => (*id, flags.clone()),
            other => panic!("tenant returned {other:?}"),
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (1, "{\"A\":true}".to_owned()),
            (2, "{\"B\":false}".to_owned())
        ]
    );
}

#[test]
fn identity_insert_permits_an_explicit_value() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.seed (id int IDENTITY(1,1) NOT NULL, name varchar(10) NOT NULL) \
         INSERT INTO dbo.seed (name) VALUES ('a')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Without the switch the explicit identity value is Msg 544.
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.seed (id, name) VALUES (0, 'system')",
    );
    assert_eq!(outcome.error.expect("refused").number, 544);

    let outcome = engine.execute(
        &mut session,
        "SET IDENTITY_INSERT seed ON; \
         INSERT INTO dbo.seed (id, name) VALUES (0, 'system'); \
         SET IDENTITY_INSERT seed OFF; \
         INSERT INTO dbo.seed (name) VALUES ('b')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id, name FROM dbo.seed ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(i32, String)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::Int(id), SqlValue::String(name)) => (*id, name.clone()),
            other => panic!("seed returned {other:?}"),
        })
        .collect();
    // The generated value stays ahead of the explicitly inserted 0.
    assert_eq!(
        rows,
        vec![
            (0, "system".to_owned()),
            (1, "a".to_owned()),
            (2, "b".to_owned())
        ]
    );
}

#[test]
fn column_default_can_call_a_scalar_function() {
    // A default is evaluated while the statement holds the catalog write
    // lock, so it must not take a read lock to resolve the function.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE FUNCTION dbo.helper_now() RETURNS DATETIME AS BEGIN RETURN GETDATE() END
GO
CREATE TABLE dbo.logged (
    id int NOT NULL,
    at datetime NOT NULL CONSTRAINT DF_logged_at DEFAULT (dbo.helper_now())
)
INSERT INTO dbo.logged (id) VALUES (1)
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT at FROM dbo.logged");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(matches!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::DateTime(_)
    ));
}

#[test]
fn dbcc_checkident_reseeds_the_identity() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.seeded (id int IDENTITY(1,1) NOT NULL, name varchar(10) NOT NULL) \
         INSERT INTO dbo.seeded (name) VALUES ('a'), ('b') \
         DBCC CHECKIDENT ('seeded', RESEED, 10) \
         INSERT INTO dbo.seeded (name) VALUES ('c')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.seeded ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1)],
            vec![SqlValue::Int(2)],
            vec![SqlValue::Int(11)],
        ]
    );

    // A parameter is accepted as the reseed value, as a seed script passes
    // one.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @next int = 20; DBCC CHECKIDENT ('seeded', RESEED, @next); \
         INSERT INTO dbo.seeded (name) VALUES ('e')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.seeded WHERE name = 'e'");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(21));

    // `RESEED` without a value keeps the identity at the column's highest
    // value (21 here), as SQL Server 2022 does: the next id is 22.
    let outcome = engine.execute(
        &mut session,
        "DBCC CHECKIDENT ('seeded', RESEED); INSERT INTO dbo.seeded (name) VALUES ('d')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.seeded WHERE name = 'd'");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(22));
}

#[test]
fn update_from_joins_its_sources() {
    // The corpus repairs orphan references with `UPDATE l SET … FROM t l LEFT
    // JOIN u … WHERE u.id IS NULL`.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.users (id int NOT NULL PRIMARY KEY, name varchar(20) NOT NULL) \
         CREATE TABLE dbo.log (id int NOT NULL PRIMARY KEY, user_id int NOT NULL) \
         INSERT INTO dbo.users (id, name) VALUES (1, 'ada'), (2, 'grace') \
         INSERT INTO dbo.log (id, user_id) VALUES (10, 1), (11, 2), (12, 99)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "UPDATE l SET l.user_id = 1 \
         FROM dbo.log l LEFT JOIN dbo.users u ON u.id = l.user_id \
         WHERE u.id IS NULL",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id, user_id FROM dbo.log ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(10), SqlValue::Int(1)],
            vec![SqlValue::Int(11), SqlValue::Int(2)],
            vec![SqlValue::Int(12), SqlValue::Int(1)],
        ]
    );
}

#[test]
fn output_into_a_table_variable() {
    // TypeORM captures generated keys with `OUTPUT INSERTED.id INTO @keys`.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.item (id int IDENTITY(1,1) NOT NULL, name varchar(20) NOT NULL) \
         DECLARE @keys TABLE (id int NOT NULL) \
         INSERT INTO dbo.item (name) OUTPUT INSERTED.id INTO @keys VALUES ('a'), ('b') \
         SELECT id FROM @keys ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    // The captured rows are the result of the SELECT, not of the INSERT.
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]]
    );
}

#[test]
fn update_chained_assignment_sets_the_column_and_variable() {
    // `SET @sequencial = sequencial = sequencial + n` gives the variable the
    // new column value; the corpus's sequence generator depends on it.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.seq (id int NOT NULL PRIMARY KEY, value int NOT NULL) \
         INSERT INTO dbo.seq (id, value) VALUES (1, 10) \
         DECLARE @sequencial numeric(18) \
         UPDATE dbo.seq SET @sequencial = value = value + 5 WHERE id = 1 \
         SELECT @sequencial AS captured, value FROM dbo.seq WHERE id = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets[0].rows[0];
    assert_eq!(row[0].to_display_string(), "15");
    assert_eq!(row[1].to_display_string(), "15");
}

#[test]
fn integer_zero_converts_to_the_datetime_epoch() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.dates (id int NOT NULL, at datetime NOT NULL) \
         INSERT INTO dbo.dates (id, at) VALUES (1, 0) \
         SELECT CONVERT(VARCHAR(19), at, 120) FROM dbo.dates",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::String("1900-01-01 00:00:00".to_owned())
    );
}

#[test]
fn insert_exec_takes_the_procedure_result() {
    // The corpus materialises a procedure's result with `INSERT #t EXEC p`.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE dbo.p_rows AS BEGIN SELECT 1, 'a' UNION ALL SELECT 2, 'b' END
GO
CREATE TABLE #rows (id int NOT NULL, name varchar(10) NOT NULL)
INSERT INTO #rows (id, name) EXEC dbo.p_rows
SELECT id, name FROM #rows ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(i32, String)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::Int(id), SqlValue::String(name)) => (*id, name.clone()),
            other => panic!("rows returned {other:?}"),
        })
        .collect();
    assert_eq!(rows, vec![(1, "a".to_owned()), (2, "b".to_owned())]);
}

#[test]
fn try_cast_returns_null_instead_of_failing() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT TRY_CAST('12' AS int) AS ok, TRY_CAST('x' AS int) AS bad",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets[0].rows[0];
    assert_eq!(row[0], SqlValue::Int(12));
    assert_eq!(row[1], SqlValue::Null);
}

#[test]
fn delete_and_update_honour_top() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.top_rows (id int NOT NULL PRIMARY KEY, note int NOT NULL) \
         INSERT INTO dbo.top_rows (id, note) VALUES (1, 0), (2, 0), (3, 0)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // `TOP (1)` changes one row even though every row matches.
    let outcome = engine.execute(&mut session, "UPDATE TOP (1) dbo.top_rows SET note = 9");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.rows_affected, 1);

    let outcome = engine.execute(&mut session, "DELETE TOP (2) FROM dbo.top_rows");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.rows_affected, 2);

    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM dbo.top_rows");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));

    // A variable is a valid TOP expression.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @n int = 5\nUPDATE TOP (@n) dbo.top_rows SET note = 7",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}

#[test]
fn joined_writes_keep_composite_keys_and_duplicate_matches_in_target_order() {
    let engine = engine();
    let mut session = session();
    let result = engine.execute(
        &mut session,
        "
        CREATE TABLE pairs (a int NOT NULL, b varchar(8) NOT NULL, v int, PRIMARY KEY (a,b));
        CREATE TABLE hits (a int, b varchar(8));
        INSERT INTO pairs VALUES (2, 'Y', 0), (1, 'X', 0), (1, 'Y', 0);
        INSERT INTO hits VALUES (1, 'x'), (1, 'X'), (2, 'Y'), (NULL, 'Y');
        UPDATE p SET v = 1 FROM pairs p JOIN hits h ON p.a=h.a AND p.b=h.b;
        SELECT a,b,v FROM pairs ORDER BY a,b;
        DELETE p FROM pairs p JOIN hits h ON p.a=h.a AND p.b=h.b;
        SELECT a,b FROM pairs;",
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets[0]
            .rows
            .iter()
            .map(|r| r[2].clone())
            .collect::<Vec<_>>(),
        [SqlValue::Int(1), SqlValue::Int(0), SqlValue::Int(1)]
    );
    assert_eq!(
        result.result_sets[1].rows,
        [vec![SqlValue::Int(1), SqlValue::String("Y".into())]]
    );
}

#[test]
fn delete_from_sources_deletes_matching_rows() {
    // T-SQL: `DELETE FROM t FROM (…) x WHERE t.id = x.id`. Also the alias
    // form `DELETE x FROM t x JOIN …`.
    let engine = engine();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO teams (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c') \
         INSERT INTO accounts (id, balance) VALUES (1, 10), (2, 20), (3, 30)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "DELETE FROM teams FROM ( SELECT id FROM accounts WHERE balance > 15 ) AS doomed \
         WHERE teams.id = doomed.id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.rows_affected, 2);
    assert_eq!(
        scalar(&engine, &mut session, "SELECT COUNT(*) FROM teams"),
        SqlValue::Int(1)
    );

    // The target is implicit in the sources; the alias identifies it.
    let outcome = engine.execute(
        &mut session,
        "DELETE a FROM accounts a INNER JOIN teams t ON t.id = a.id WHERE t.name = 'a'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        scalar(&engine, &mut session, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(2)
    );
}

#[test]
fn delete_without_the_from_keyword() {
    // T-SQL allows `DELETE t WHERE …`; the FROM is optional.
    let engine = engine();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO accounts (id, balance) VALUES (1, 10), (2, 20), (3, 30) \
         DELETE accounts WHERE id = 2",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        scalar(&engine, &mut session, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(2)
    );
}

#[test]
fn verbose_truncation_warnings_follow_the_database_switch() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut session,
                "CREATE TABLE dbo.texts (label varchar(3) NULL)"
            )
            .error
            .is_none()
    );

    // The default names the column (2628).
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.texts (label) VALUES ('too long')",
    );
    let error = outcome.error.expect("the value is too wide");
    assert_eq!(error.number, 2628);
    assert!(
        error.message.contains("column 'label'"),
        "{}",
        error.message
    );

    // Turning verbose warnings off selects the legacy message (8152), which
    // carries no column name.
    let outcome = engine.execute(
        &mut session,
        "ALTER DATABASE SCOPED CONFIGURATION SET VERBOSE_TRUNCATION_WARNINGS = OFF",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.texts (label) VALUES ('too long')",
    );
    let error = outcome.error.expect("the value is too wide");
    assert_eq!(error.number, 8152);
    assert!(!error.message.contains("column"), "{}", error.message);

    // And back on.
    let outcome = engine.execute(
        &mut session,
        "ALTER DATABASE SCOPED CONFIGURATION SET VERBOSE_TRUNCATION_WARNINGS = ON",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.texts (label) VALUES ('too long')",
    );
    assert_eq!(outcome.error.expect("still too wide").number, 2628);
}

#[test]
fn nocheck_constraint_disables_foreign_key_enforcement_until_rechecked() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.fk_parent (id int NOT NULL PRIMARY KEY) \
         CREATE TABLE dbo.fk_child (id int NOT NULL PRIMARY KEY, parent_id int NOT NULL, \
            CONSTRAINT fk_child_parent FOREIGN KEY (parent_id) REFERENCES dbo.fk_parent (id))",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Enforced by default.
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.fk_child (id, parent_id) VALUES (1, 99)",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(547));

    // The seed files load orphan rows this way.
    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.fk_child NOCHECK CONSTRAINT ALL \
         INSERT INTO dbo.fk_child (id, parent_id) VALUES (1, 99)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // `WITH NOCHECK CHECK CONSTRAINT` restores enforcement without a scan.
    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.fk_child WITH NOCHECK CHECK CONSTRAINT ALL \
         INSERT INTO dbo.fk_child (id, parent_id) VALUES (2, 100)",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(547));

    // With enforcement off, the parent can be removed even while referenced.
    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.fk_child NOCHECK CONSTRAINT ALL \
         INSERT INTO dbo.fk_parent (id) VALUES (1) \
         INSERT INTO dbo.fk_child (id, parent_id) VALUES (3, 1) \
         DELETE FROM dbo.fk_parent WHERE id = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}

#[test]
fn on_delete_cascade_removes_the_child_rows() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.cascade_parent (id int NOT NULL PRIMARY KEY) \
         CREATE TABLE dbo.cascade_child (id int NOT NULL PRIMARY KEY, parent_id int NOT NULL, \
            CONSTRAINT fk_cascade FOREIGN KEY (parent_id) REFERENCES dbo.cascade_parent (id) \
            ON DELETE CASCADE) \
         INSERT INTO dbo.cascade_parent (id) VALUES (1), (2) \
         INSERT INTO dbo.cascade_child (id, parent_id) VALUES (10, 1), (11, 2)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "DELETE FROM dbo.cascade_parent WHERE id = 1");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.cascade_child ORDER BY id");
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(11)]]);

    // The seed re-adds the constraint with the action, so ALTER must honour it.
    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.cascade_child DROP CONSTRAINT fk_cascade \
         ALTER TABLE dbo.cascade_child ADD CONSTRAINT fk_cascade FOREIGN KEY (parent_id) \
            REFERENCES dbo.cascade_parent (id) ON DELETE CASCADE \
         DELETE FROM dbo.cascade_parent",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM dbo.cascade_child");
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(0)]]);

    // Without the action the parent delete is blocked again.
    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.cascade_child DROP CONSTRAINT fk_cascade \
         ALTER TABLE dbo.cascade_child ADD CONSTRAINT fk_cascade FOREIGN KEY (parent_id) \
            REFERENCES dbo.cascade_parent (id) \
         INSERT INTO dbo.cascade_parent (id) VALUES (3) \
         INSERT INTO dbo.cascade_child (id, parent_id) VALUES (12, 3) \
         DELETE FROM dbo.cascade_parent WHERE id = 3",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(547));
}

#[test]
fn default_is_rejected_for_an_identity_column() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.identity_default (id int IDENTITY(1,1) NOT NULL PRIMARY KEY, name varchar(10) NOT NULL) \
         INSERT INTO dbo.identity_default (id, name) VALUES (DEFAULT, 'a')",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(544));
}

#[test]
fn trailing_spaces_that_do_not_fit_are_dropped() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE pad (v varchar(5), n nvarchar(5));
         INSERT INTO pad VALUES ('ITEM1     ', N'ab        ');
         SELECT DATALENGTH(v), LEN(n) FROM pad",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets.last().unwrap().rows[0];
    assert_eq!(row[0], SqlValue::Int(5));
    assert_eq!(row[1], SqlValue::Int(2));
    let outcome = engine.execute(&mut session, "INSERT INTO pad (v) VALUES ('ITEM1X')");
    assert_eq!(outcome.error.map(|error| error.number), Some(2628));
}

#[test]
fn unique_key_cache_follows_updates_and_deletes() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.cache_test (id int NOT NULL PRIMARY KEY, v int);
         INSERT INTO dbo.cache_test VALUES (1, 10), (2, 20)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The duplicate is caught against the cached key set.
    let outcome = engine.execute(&mut session, "INSERT INTO dbo.cache_test VALUES (2, 30)");
    assert_eq!(outcome.error.map(|error| error.number), Some(2627));

    // Moving a key frees the old value and occupies the new one.
    let outcome = engine.execute(
        &mut session,
        "UPDATE dbo.cache_test SET id = 3 WHERE id = 2;
         INSERT INTO dbo.cache_test VALUES (2, 30)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "INSERT INTO dbo.cache_test VALUES (3, 40)");
    assert_eq!(outcome.error.map(|error| error.number), Some(2627));

    // Deleting a key lets the same key be inserted again.
    let outcome = engine.execute(
        &mut session,
        "DELETE FROM dbo.cache_test WHERE id = 2;
         INSERT INTO dbo.cache_test VALUES (2, 50)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}

#[test]
fn numeric_precision_overflow_is_8115() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    let outcome = engine.execute(&mut session, "SELECT CAST(100000 AS numeric(4,0))");
    let error = outcome.error.expect("100000 does not fit numeric(4,0)");
    assert_eq!(error.number, 8115);
    assert_eq!(
        error.message,
        "Arithmetic overflow error converting int to data type numeric."
    );

    // The same limit applies to a DECLARE initializer and to SET.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @n numeric(4,0) = CAST(100000 AS int); SET @n = 20000",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(8115));

    // Inside the precision it round-trips.
    let outcome = engine.execute(&mut session, "SELECT CAST(9999 AS numeric(4,0))");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::Decimal(rust_decimal::Decimal::new(9999, 0))
    );
}

#[test]
fn varchar_and_char_width_checks_count_cp1252_characters_not_utf8_bytes() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.notes (v varchar(10) NOT NULL, c char(10) NOT NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Ten accented Latin-1 characters occupy 20 UTF-8 bytes but only 10 bytes
    // in CP1252, so they fit both varchar(10) and char(10).
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.notes (v, c) VALUES ('áéíóúãõçÊÔ', 'ÀÁÂÃÇÉÊÍÓÔ');
         SELECT v, c FROM dbo.notes",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows[0],
        vec![
            SqlValue::String("áéíóúãõçÊÔ".to_owned()),
            SqlValue::String("ÀÁÂÃÇÉÊÍÓÔ".to_owned()),
        ]
    );

    // Eleven accented characters still report Msg 2628 truncation.
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.notes (v, c) VALUES ('áéíóúãõçÊÔü', 'ok')",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(2628));
}
