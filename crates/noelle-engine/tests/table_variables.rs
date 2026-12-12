//! Table variables and temp-table DDL (S1: C1-C5).
//!
//! A table variable is a table that lives in one batch: `DECLARE @t TABLE (…)`
//! creates it, DML treats it like `#t`, and the batch boundary drops it. The
//! temp-table checks cover the DDL a corpus applies after `CREATE TABLE #t`:
//! `ALTER TABLE … ADD PRIMARY KEY|UNIQUE` and `CREATE INDEX`.

use noelle_engine::catalog::Catalog;
use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn engine() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    Engine::with_catalog(catalog)
}

fn text(value: &str) -> SqlValue {
    SqlValue::String(value.to_owned())
}

#[test]
fn table_variable_round_trip() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    // Declare, insert two rows, update one, delete the other, then read back:
    // all of it is one batch, because the table variable dies with the batch.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @t TABLE (id int NOT NULL, name varchar(20) NULL)\n\
         INSERT INTO @t (id, name) VALUES (1, 'ada'), (2, 'grace')\n\
         UPDATE @t SET name = 'ada lovelace' WHERE id = 1\n\
         DELETE FROM @t WHERE id = 2\n\
         SELECT * FROM @t",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    assert_eq!(
        result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        vec!["id", "name"]
    );
    assert_eq!(
        result.rows,
        vec![vec![SqlValue::Int(1), text("ada lovelace")]],
        "the update and delete must apply to the table variable"
    );

    // A table variable is invisible to every other session.
    let mut other = Session::new("demo", "sa");
    let outcome = engine.execute(&mut other, "SELECT id FROM @t");
    assert_eq!(
        outcome
            .error
            .expect("a table variable is per session")
            .number,
        1087
    );

    // The declared shape is enforced: `id` is NOT NULL.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @n TABLE (id int NOT NULL)\nINSERT INTO @n (id) VALUES (NULL)",
    );
    assert_eq!(outcome.error.expect("NULL violates NOT NULL").number, 515);
}

#[test]
fn duplicate_table_variable_is_2714() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    let outcome = engine.execute(
        &mut session,
        "DECLARE @t TABLE (id int NOT NULL)\nINSERT INTO @t (id) VALUES (1)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The same name in the same batch is an existing object, not a shadow.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @t TABLE (id int NOT NULL)\n\
         INSERT INTO @t (id) VALUES (1)\n\
         DECLARE @t TABLE (id int NOT NULL)",
    );
    let error = outcome
        .error
        .expect("a repeated table-variable declaration fails");
    assert_eq!(error.number, 2714);
    assert_eq!(
        error.message,
        "There is already an object named '@t' in the database."
    );
}

#[test]
fn table_variable_scope_ends_at_go() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    // The declaration and its insert are one batch; `GO` closes the scope, so
    // the read after it cannot see `@t`.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @t TABLE (id int NOT NULL)\n\
         INSERT INTO @t (id) VALUES (1)\n\
         GO\n\
         SELECT id FROM @t",
    );
    let error = outcome
        .error
        .expect("a table variable is out of scope after GO");
    assert_eq!(error.number, 1087);
    assert_eq!(error.message, "Must declare the table variable \"@t\".");

    // The batch boundary was the end of the scope, so a later batch cannot see
    // it either.
    let outcome = engine.execute(&mut session, "SELECT id FROM @t");
    assert_eq!(
        outcome
            .error
            .expect("the table variable did not survive the batch")
            .number,
        1087
    );

    // And the name is free again: the scope ended rather than the object
    // lingering.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @t TABLE (id int NOT NULL)\nINSERT INTO @t (id) VALUES (7)\nSELECT id FROM @t",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(7)]]);
}

#[test]
fn alter_temp_table_adds_primary_key() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    assert!(
        engine
            .execute(
                &mut session,
                "CREATE TABLE #t (id int NOT NULL, note varchar(10) NULL)"
            )
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut session, "ALTER TABLE #t ADD PRIMARY KEY (id)");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let temp = session.temp_table("#t").expect("#t exists");
    assert_eq!(
        temp.primary_key.as_ref().map(|key| key.columns.clone()),
        Some(vec!["id".to_owned()]),
        "ALTER TABLE must attach the key to the session's temp table"
    );

    assert!(
        engine
            .execute(&mut session, "INSERT INTO #t (id, note) VALUES (1, 'a')")
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "INSERT INTO #t (id, note) VALUES (2, 'b')")
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut session, "INSERT INTO #t (id, note) VALUES (1, 'c')");
    let error = outcome
        .error
        .expect("the primary key rejects the duplicate");
    assert_eq!(error.number, 2627);
    assert!(
        error.message.contains("PRIMARY KEY constraint"),
        "{}",
        error.message
    );

    let outcome = engine.execute(&mut session, "SELECT id, note FROM #t ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), text("a")],
            vec![SqlValue::Int(2), text("b")],
        ],
        "the failed insert must not leave a row behind"
    );

    // `ADD UNIQUE` follows the same path and produces the same error number.
    assert!(
        engine
            .execute(&mut session, "CREATE TABLE #u (code int NOT NULL)")
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut session, "ALTER TABLE #u ADD UNIQUE (code)");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(
        engine
            .execute(&mut session, "INSERT INTO #u (code) VALUES (5)")
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut session, "INSERT INTO #u (code) VALUES (5)");
    let error = outcome
        .error
        .expect("the unique constraint rejects the duplicate");
    assert_eq!(error.number, 2627);
    assert!(
        error.message.contains("UNIQUE constraint"),
        "{}",
        error.message
    );
}

#[test]
fn temp_table_index_is_usable() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    assert!(
        engine
            .execute(
                &mut session,
                "CREATE TABLE #orders (id int NOT NULL, customer_id int NOT NULL, note varchar(20) NULL)\n\
                 INSERT INTO #orders (id, customer_id, note) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 20, 'c')",
            )
            .error
            .is_none()
    );

    // `INCLUDE` columns are part of the index but not of its key, as in T-SQL.
    let outcome = engine.execute(
        &mut session,
        "CREATE INDEX ix_orders_customer ON #orders (customer_id) INCLUDE (note)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let temp = session.temp_table("#orders").expect("#orders exists");
    assert_eq!(temp.indexes.len(), 1);
    assert_eq!(temp.indexes[0].name, "ix_orders_customer");
    assert_eq!(temp.indexes[0].columns, vec!["customer_id".to_owned()]);
    assert_eq!(temp.indexes[0].include, vec!["note".to_owned()]);

    // A later query in the same session reads the indexed temp table.
    let outcome = engine.execute(
        &mut session,
        "SELECT id, note FROM #orders WHERE customer_id = 20 ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(2), text("b")],
            vec![SqlValue::Int(3), text("c")],
        ]
    );

    // A unique index is enforced by later writes, so the index is live state
    // rather than a name the catalog forgets.
    let outcome = engine.execute(
        &mut session,
        "CREATE UNIQUE INDEX ux_orders_note ON #orders (note)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO #orders (id, customer_id, note) VALUES (4, 40, 'a')",
    );
    let error = outcome
        .error
        .expect("the unique index rejects the duplicate note");
    assert_eq!(error.number, 2601);
    assert_eq!(
        error.message,
        "Cannot insert duplicate key row in object 'dbo.#orders' with unique index \
         'ux_orders_note'. The duplicate key value is (a)."
    );
}

#[test]
fn table_variable_ignores_inline_index_clauses() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    // T-SQL lets a table variable declare storage indexes inline. They do
    // not change the rows, and the definition parser must not read
    // `INDEX ix_coordenada (…)` as a column whose type is `ix_coordenada`.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @aeroporto TABLE ( \
             seqaeroporto NUMERIC(9) PRIMARY KEY, \
             codiata VARCHAR(5) COLLATE Latin1_General_CI_AS NOT NULL, \
             latitude NUMERIC(11,7) NOT NULL, \
             longitude NUMERIC(11,7) NOT NULL, \
             INDEX ix_coordenada (latitude, longitude) \
         ) \
         INSERT INTO @aeroporto (seqaeroporto, codiata, latitude, longitude) \
         VALUES (1, 'ORG', 1.5, 2.5) \
         SELECT COUNT(*) FROM @aeroporto",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));

    let outcome = engine.execute(
        &mut session,
        "DECLARE @t TABLE (id int NOT NULL, UNIQUE NONCLUSTERED INDEX ux_t (id)) \
         INSERT INTO @t (id) VALUES (1), (2) \
         SELECT COUNT(*) FROM @t",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(2));
}
