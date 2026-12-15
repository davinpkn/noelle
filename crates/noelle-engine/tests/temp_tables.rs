//! Temp-table acceptance tests for S4 (C28, C29).

use noelle_engine::catalog::{Catalog, KeyConstraint, Table, TableColumn};
use noelle_engine::{Engine, Session};
use noelle_types::{SqlType, SqlValue};

fn engine() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    catalog.database_mut("demo").unwrap().insert_table(
        Table::new(
            "dbo",
            "people",
            vec![
                TableColumn::not_null("id", SqlType::Int),
                TableColumn::not_null("name", SqlType::VarChar { length: 20 }),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_people", ["id"])),
    );
    let engine = Engine::with_catalog(catalog);
    let mut session = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO people (id, name) VALUES (1, 'ada'), (2, 'grace')",
            )
            .error
            .is_none()
    );
    engine
}

#[test]
fn select_into_temp() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    let outcome = engine.execute(
        &mut session,
        "SELECT id, name INTO #people FROM people WHERE id = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let temp = session
        .temp_table("#people")
        .expect("temp table must exist");
    assert_eq!(temp.columns.len(), 2);
    assert_eq!(temp.columns[0].name, "id");
    assert_eq!(temp.columns[0].data_type, SqlType::Int);
    assert_eq!(temp.columns[1].name, "name");
    assert_eq!(temp.columns[1].data_type, SqlType::VarChar { length: 20 });
    assert_eq!(temp.rows.len(), 1);

    let outcome = engine.execute(&mut session, "SELECT id, name FROM #people");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0][0], SqlValue::Int(1));
    assert_eq!(result.rows[0][1], SqlValue::String("ada".to_owned()));

    // A temp table joins like a base table: an unmatched temp row is filtered
    // out and the base-table column is projected next to the temp columns.
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO #people (id, name) VALUES (9, 'nobody')"
            )
            .error
            .is_none()
    );
    let outcome = engine.execute(
        &mut session,
        "SELECT t.id, t.name, b.name AS base_name \
         FROM #people t JOIN people b ON b.id = t.id \
         ORDER BY t.id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    let names: Vec<&str> = result
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect();
    assert_eq!(names, vec!["id", "name", "base_name"]);
    assert_eq!(
        result.rows,
        vec![vec![
            SqlValue::Int(1),
            SqlValue::String("ada".to_owned()),
            SqlValue::String("ada".to_owned()),
        ]],
        "only the temp row with a matching base row must survive the join"
    );

    // A temp table is invisible to every other session.
    let mut other = Session::new("demo", "sa");
    let outcome = engine.execute(&mut other, "SELECT id FROM #people");
    assert_eq!(outcome.error.unwrap().number, 208);

    // `SELECT *` keeps the declared column shapes and every source row.
    assert!(
        engine
            .execute(&mut session, "SELECT * INTO #all FROM people")
            .error
            .is_none()
    );
    let temp = session.temp_table("#all").expect("temp table must exist");
    assert_eq!(temp.columns.len(), 2);
    assert_eq!(temp.rows.len(), 2);
    let outcome = engine.execute(&mut session, "SELECT id, name FROM #all");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows.len(), 2);
}

#[test]
fn session_close_drops_temp() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    assert!(
        engine
            .execute(&mut session, "CREATE TABLE #scratch (id int NOT NULL)")
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "INSERT INTO #scratch (id) VALUES (7)")
            .error
            .is_none()
    );
    assert!(session.temp_table("#scratch").is_some());
    assert_eq!(session.temp_table_count(), 1);

    engine.close_session(&mut session);
    assert_eq!(session.temp_table_count(), 0);
    assert!(session.temp_table("#scratch").is_none());

    // The name is free for a new session, and the old data is gone.
    let mut other = Session::new("demo", "sa");
    let outcome = engine.execute(&mut other, "SELECT id FROM #scratch");
    assert_eq!(outcome.error.unwrap().number, 208);
    assert!(
        engine
            .execute(&mut other, "CREATE TABLE #scratch (id int NOT NULL)")
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut other, "SELECT id FROM #scratch");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.result_sets[0].rows.is_empty());
}

#[test]
fn scoped_point_updates_follow_row_moves_and_check_other_keys() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");
    let result = engine.execute(
        &mut session,
        "
        CREATE TABLE #work (id bigint PRIMARY KEY, v int);
        INSERT INTO #work VALUES (10,1),(20,2),(30,3);
        DECLARE @id bigint = 20;
        UPDATE #work SET v=v+1 WHERE id=@id;
        DELETE FROM #work WHERE id=10;
        UPDATE #work SET v=v+1 WHERE id=@id;
        UPDATE #work SET id=40 WHERE id=@id;
        INSERT INTO #work VALUES (20,5);
        UPDATE #work SET v=v+1 WHERE id=@id;
        SELECT v FROM #work ORDER BY id;",
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets[0].rows,
        [6, 3, 4].map(|n| vec![SqlValue::Int(n)])
    );
    let duplicate = engine.execute(
        &mut session,
        "
        CREATE TABLE #other (id int PRIMARY KEY, v int UNIQUE);
        INSERT INTO #other VALUES (1, 10), (2, 20);
        UPDATE #other SET v = 10 WHERE id = 2;",
    );
    assert_eq!(duplicate.error.unwrap().number, 2627);
}

#[test]
fn temp_tables_support_dml_and_drop() {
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
    assert!(
        engine
            .execute(&mut session, "INSERT INTO #t (id, note) VALUES (1, 'a')")
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "UPDATE #t SET note = 'b' WHERE id = 1")
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "DELETE FROM #t WHERE id = 2")
            .error
            .is_none()
    );
    let outcome = engine.execute(&mut session, "SELECT note FROM #t WHERE id = 1");
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::String("b".to_owned())
    );

    assert!(
        engine
            .execute(&mut session, "DROP TABLE #t")
            .error
            .is_none()
    );
    assert!(session.temp_table("#t").is_none());

    // TRUNCATE on a temp table keeps it, unlike DROP.
    assert!(
        engine
            .execute(&mut session, "CREATE TABLE #u (id int NOT NULL)")
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "INSERT INTO #u (id) VALUES (1)")
            .error
            .is_none()
    );
    assert!(
        engine
            .execute(&mut session, "TRUNCATE TABLE #u")
            .error
            .is_none()
    );
    assert_eq!(session.temp_table("#u").unwrap().rows.len(), 0);
}

#[test]
fn a_dynamic_batch_drops_only_the_temp_tables_it_creates() {
    // `sp_executesql` runs a nested scope: its own `#temp` disappears when the
    // batch returns, but temp tables created before it stay visible.
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    assert!(
        engine
            .execute(&mut session, "CREATE TABLE #outer (id int NOT NULL)")
            .error
            .is_none()
    );

    let outcome = engine.execute_dynamic_batch(
        &mut session,
        "CREATE TABLE #inner (id int NOT NULL); \
         INSERT INTO #inner (id) VALUES (1); \
         SELECT COUNT(*) FROM #outer",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The inner table is gone; the outer one remains.
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM #inner");
    assert_eq!(outcome.error.expect("inner table was dropped").number, 208);
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM #outer");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}
