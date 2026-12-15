//! Relational SELECT acceptance tests (C15-C22).
//!
//! Tables are built directly through the catalog API: these tests exercise the
//! query executor, not the DDL loader.

use noelle_engine::catalog::{Catalog, Table, TableColumn};
use noelle_engine::{Engine, Session};
use noelle_types::{Column, ResultSet, SqlType, SqlValue};
use rust_decimal::Decimal;

fn int(name: &str) -> Column {
    Column::not_null(name, SqlType::Int)
}

fn nullable_int(name: &str) -> Column {
    Column::nullable(name, SqlType::Int)
}

fn varchar(name: &str, length: u16) -> Column {
    Column::not_null(name, SqlType::VarChar { length })
}

fn decimal(name: &str) -> Column {
    Column::not_null(
        name,
        SqlType::Decimal {
            precision: 10,
            scale: 2,
        },
    )
}

fn v(value: i32) -> SqlValue {
    SqlValue::Int(value)
}

fn s(value: &str) -> SqlValue {
    SqlValue::String(value.to_owned())
}

fn money(value: i64) -> SqlValue {
    SqlValue::Decimal(Decimal::new(value, 2))
}

fn table(name: &str, columns: Vec<Column>, rows: Vec<Vec<SqlValue>>) -> Table {
    let columns = columns
        .into_iter()
        .map(|column| TableColumn::new(column.name, column.data_type, column.nullable))
        .collect();
    let mut table = Table::new("dbo", name, columns);
    table.rows = rows;
    table
}

fn fixture() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").expect("demo database");
    database.insert_table(table(
        "country",
        vec![int("id"), varchar("name", 30)],
        vec![
            vec![v(1), s("Brazil")],
            vec![v(2), s("France")],
            vec![v(3), s("Japan")],
            vec![v(4), s("Chile")],
            vec![v(5), s("Peru")],
        ],
    ));
    database.insert_table(table(
        "airport",
        vec![
            int("id"),
            varchar("code", 3),
            varchar("name", 40),
            nullable_int("country_id"),
        ],
        vec![
            vec![v(1), s("GRU"), s("guarulhos"), v(1)],
            vec![v(2), s("CDG"), s("Charles de Gaulle"), v(2)],
            vec![v(3), s("NRT"), s("narita"), v(3)],
            vec![v(4), s("ORY"), s("Orly"), v(2)],
            vec![v(5), s("ITU"), s("Itu"), v(1)],
            vec![v(6), s("XXX"), s("nowhere"), SqlValue::Null],
            vec![v(9), s("SCL"), s("Santiago"), v(4)],
        ],
    ));
    database.insert_table(table(
        "flight",
        vec![
            int("id"),
            nullable_int("airport_id"),
            decimal("amount"),
            varchar("code", 10),
        ],
        vec![
            vec![v(1), v(1), money(10_000), s("LA1")],
            vec![v(2), v(1), money(5_050), s("LA2")],
            vec![v(3), v(2), money(20_000), s("AF1")],
            vec![v(4), v(2), money(7_525), s("AF2")],
            vec![v(5), v(2), money(1_000), s("AF3")],
            vec![v(6), v(3), money(30_000), s("JL1")],
            vec![v(7), v(6), money(2_000), s("XX1")],
            vec![v(8), v(5), money(4_000), s("LA3")],
            vec![v(9), v(4), money(6_000), s("AF4")],
            vec![v(10), SqlValue::Null, money(500), s("NO1")],
        ],
    ));
    database.insert_table(table(
        "fare",
        vec![int("id"), int("flight_id"), decimal("amount")],
        vec![
            vec![v(1), v(1), money(1_025)],
            vec![v(2), v(1), money(2_025)],
            vec![v(3), v(2), money(510)],
            vec![v(4), v(2), money(90)],
            vec![v(5), v(3), money(10_000)],
            vec![v(6), v(4), money(3_333)],
            vec![v(7), v(4), money(1_667)],
        ],
    ));
    database.insert_table(table(
        "passenger",
        vec![
            int("id"),
            int("flight_id"),
            varchar("seat", 4),
            varchar("name", 40),
        ],
        vec![
            vec![v(1), v(1), s("1A"), s("Ana")],
            vec![v(2), v(1), s("1B"), s("Bia")],
            vec![v(3), v(2), s("2A"), s("Caio")],
            vec![v(4), v(3), s("1A"), s("Dora")],
            vec![v(5), v(6), s("3C"), s("Eva")],
        ],
    ));
    database.insert_table(table(
        "score",
        vec![int("id"), int("group_id"), int("points")],
        vec![
            vec![v(1), v(1), v(10)],
            vec![v(2), v(1), v(10)],
            vec![v(3), v(1), v(20)],
            vec![v(4), v(2), v(5)],
            vec![v(5), v(2), v(5)],
        ],
    ));
    Engine::with_catalog(catalog)
}

fn session() -> Session {
    Session::new("demo", "sa")
}

fn run(engine: &Engine, sql: &str) -> ResultSet {
    let outcome = engine.execute(&mut session(), sql);
    assert!(
        outcome.error.is_none(),
        "query failed: {:?}\nSQL: {sql}",
        outcome.error
    );
    outcome
        .result_sets
        .into_iter()
        .next()
        .expect("a result set")
}

fn scalar(engine: &Engine, sql: &str) -> SqlValue {
    let result = run(engine, sql);
    result.rows[0][0].clone()
}

fn strings(result: &ResultSet, column: usize) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| row[column].to_display_string())
        .collect()
}

#[test]
fn inner_join() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT a.code AS code, f.id AS flight \
         FROM airport a JOIN flight f ON a.id = f.airport_id \
         ORDER BY f.id",
    );
    let actual: Vec<(String, i32)> = result
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(id) = row[1] else {
                panic!("flight id is not an int: {:?}", row[1]);
            };
            (row[0].to_display_string(), id)
        })
        .collect();
    let expected: Vec<(String, i32)> = [
        ("GRU", 1),
        ("GRU", 2),
        ("CDG", 3),
        ("CDG", 4),
        ("CDG", 5),
        ("NRT", 6),
        ("XXX", 7),
        ("ITU", 8),
        ("ORY", 9),
    ]
    .into_iter()
    .map(|(code, id)| (code.to_owned(), id))
    .collect();
    assert_eq!(actual, expected);
    assert!(
        !actual.iter().any(|(code, _)| code == "SCL"),
        "an airport with no flight must not appear"
    );

    // A nullable foreign key joins like any other value: the NULL airport_id of
    // flight 10 matches no airport.
    let count = scalar(
        &engine,
        "SELECT COUNT(*) AS n FROM flight f JOIN airport a ON a.id = f.airport_id",
    );
    assert_eq!(count, SqlValue::Int(9));
}

#[test]
fn reversed_datetime_seek_bounds_match_no_rows() {
    let result = run(&Engine::new(), "CREATE TABLE events (k int, t datetime);
        INSERT INTO events SELECT TOP 20 1, CAST('20240102' AS datetime) FROM sys.all_columns;
        SELECT k FROM events WHERE k = 1 AND t BETWEEN CAST('20240103' AS datetime) AND CAST('20240101' AS datetime)");
    assert!(result.rows.is_empty());
}

#[test]
fn correlated_apply_probes_both_keys_and_preserves_fanout() {
    let engine = Engine::new();
    let setup = engine.execute(
        &mut session(),
        "
        CREATE TABLE items (a int, b int, label varchar(20));
        INSERT INTO items SELECT 1, column_id, 'ignored' FROM sys.all_columns;
        INSERT INTO items VALUES (1, 301, 'Team A'), (1, 301, 'team B'),
            (2, 301, 'team C'), (1, 302, 'team D'), (1, NULL, 'team E');",
    );
    assert!(setup.error.is_none(), "{:?}", setup.error);
    let result = run(&engine, "
        SELECT d.id, x.label FROM (VALUES (1,1,301),(2,2,301),(3,1,302),(4,1,NULL),(5,2,302)) d(id,a,b)
        OUTER APPLY (SELECT s.label FROM items s WHERE s.a=d.a AND d.b=s.b AND s.label LIKE 'team %') x");
    assert_eq!(
        result.rows,
        [
            vec![v(1), SqlValue::String("Team A".into())],
            vec![v(1), SqlValue::String("team B".into())],
            vec![v(2), SqlValue::String("team C".into())],
            vec![v(3), SqlValue::String("team D".into())],
            vec![v(4), SqlValue::Null],
            vec![v(5), SqlValue::Null],
        ]
    );
}

#[test]
fn indexed_left_join_preserves_nulls_duplicates_and_residuals() {
    let engine = Engine::new();
    let setup = engine.execute(
        &mut session(),
        "
        CREATE TABLE matches (k int, n int);
        INSERT INTO matches SELECT 0, column_id FROM sys.all_columns;
        INSERT INTO matches VALUES (1, 20), (1, 10), (NULL, 30);",
    );
    assert!(setup.error.is_none(), "{:?}", setup.error);
    let sql = "SELECT d.id, m.n FROM (VALUES (1,1),(2,NULL),(3,2),(4,1)) d(id,k)
               LEFT JOIN matches m ON m.k=d.k";
    let joined = run(&engine, sql);
    assert_eq!(
        joined.rows,
        [
            vec![v(1), v(20)],
            vec![v(1), v(10)],
            vec![v(2), SqlValue::Null],
            vec![v(3), SqlValue::Null],
            vec![v(4), v(20)],
            vec![v(4), v(10)],
        ]
    );
    let filtered = run(&engine, &format!("{sql} AND m.n=10"));
    assert_eq!(
        filtered.rows,
        [
            vec![v(1), v(10)],
            vec![v(2), SqlValue::Null],
            vec![v(3), SqlValue::Null],
            vec![v(4), v(10)],
        ]
    );
}

#[test]
fn column_metadata_retains_numeric_synonym() {
    let engine = Engine::new();
    let result = run(&engine, "CREATE TABLE amounts (a numeric(10,2), b decimal(10,2));
        ALTER TABLE amounts ADD c numeric(18,0) NULL;
        SELECT DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME='amounts' ORDER BY ORDINAL_POSITION");
    assert_eq!(
        result.rows,
        ["numeric", "decimal", "numeric"].map(|s| vec![SqlValue::String(s.into())])
    );
}

#[test]
fn apply_matches_lateral() {
    let engine = fixture();

    let cross: ResultSet = run(
        &engine,
        "SELECT c.name AS country, x.cnt AS airports \
         FROM country c \
         CROSS APPLY (SELECT COUNT(*) AS cnt FROM airport a WHERE a.country_id = c.id) x \
         ORDER BY c.name",
    );
    let lateral = run(
        &engine,
        "SELECT c.name AS country, COUNT(a.id) AS airports \
         FROM country c LEFT JOIN airport a ON a.country_id = c.id \
         GROUP BY c.name ORDER BY c.name",
    );
    assert_eq!(
        cross.rows, lateral.rows,
        "CROSS APPLY must match LEFT JOIN + GROUP BY"
    );
    let actual: Vec<(String, i32)> = cross
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(cnt) = row[1] else {
                panic!("count is not an int: {:?}", row[1]);
            };
            (row[0].to_display_string(), cnt)
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("Brazil".to_owned(), 2),
            ("Chile".to_owned(), 1),
            ("France".to_owned(), 2),
            ("Japan".to_owned(), 1),
            ("Peru".to_owned(), 0),
        ]
    );

    // A correlated derived table that returns zero rows distinguishes CROSS
    // APPLY from OUTER APPLY.
    let cross = run(
        &engine,
        "SELECT c.name AS country, x.code AS code \
         FROM country c \
         CROSS APPLY (SELECT a.code AS code FROM airport a WHERE a.country_id = c.id AND a.code = 'CDG') x \
         ORDER BY c.name",
    );
    assert_eq!(strings(&cross, 0), vec!["France".to_owned()]);
    assert_eq!(strings(&cross, 1), vec!["CDG".to_owned()]);

    let outer = run(
        &engine,
        "SELECT c.name AS country, x.code AS code \
         FROM country c \
         OUTER APPLY (SELECT a.code AS code FROM airport a WHERE a.country_id = c.id AND a.code = 'CDG') x \
         ORDER BY c.name",
    );
    let lateral = run(
        &engine,
        "SELECT c.name AS country, a.code AS code \
         FROM country c LEFT JOIN airport a ON a.country_id = c.id AND a.code = 'CDG' \
         ORDER BY c.name",
    );
    assert_eq!(outer.rows, lateral.rows, "OUTER APPLY must match LEFT JOIN");
    assert_eq!(
        strings(&outer, 0),
        vec!["Brazil", "Chile", "France", "Japan", "Peru"]
    );
    let codes: Vec<Option<String>> = outer
        .rows
        .iter()
        .map(|row| (!row[1].is_null()).then(|| row[1].to_display_string()))
        .collect();
    assert_eq!(codes, vec![None, None, Some("CDG".to_owned()), None, None]);
}

#[test]
fn group_sum_preserves_scale() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT flight_id, SUM(amount) AS total \
         FROM fare GROUP BY flight_id ORDER BY flight_id",
    );
    assert_eq!(strings(&result, 0), vec!["1", "2", "3", "4"]);
    assert_eq!(
        strings(&result, 1),
        vec!["30.50", "6.00", "100.00", "50.00"]
    );
    assert_eq!(
        result.columns[1].data_type,
        SqlType::Decimal {
            precision: 38,
            scale: 2
        }
    );
    for row in &result.rows {
        let SqlValue::Decimal(total) = &row[1] else {
            panic!("SUM(decimal) must stay decimal, found {:?}", row[1]);
        };
        assert_eq!(total.scale(), 2, "SUM must preserve the input scale");
    }
    assert_eq!(result.rows[0][1], SqlValue::Decimal(Decimal::new(3_050, 2)));

    // HAVING filters whole groups after aggregation.
    let having = run(
        &engine,
        "SELECT flight_id, SUM(amount) AS total FROM fare \
         GROUP BY flight_id HAVING SUM(amount) > 40.00 ORDER BY flight_id",
    );
    assert_eq!(strings(&having, 0), vec!["3", "4"]);

    // The empty aggregate still produces one row.
    let empty = run(
        &engine,
        "SELECT SUM(amount) AS total FROM fare WHERE flight_id = 999",
    );
    assert_eq!(empty.rows.len(), 1);
    assert_eq!(empty.rows[0][0], SqlValue::Null);
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) AS n FROM fare WHERE flight_id = 999"
        ),
        SqlValue::Int(0)
    );
}

#[test]
fn row_number_partitions() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT country_id, id, \
            ROW_NUMBER() OVER (PARTITION BY country_id ORDER BY id DESC) AS rn \
         FROM airport ORDER BY country_id, id",
    );
    let actual: Vec<(Option<i32>, i32, i64)> = result
        .rows
        .iter()
        .map(|row| {
            let country = match row[0] {
                SqlValue::Null => None,
                SqlValue::Int(value) => Some(value),
                ref other => panic!("country_id is not an int: {other:?}"),
            };
            let SqlValue::Int(id) = row[1] else {
                panic!("airport id is not an int: {:?}", row[1]);
            };
            let SqlValue::BigInt(rn) = row[2] else {
                panic!("ROW_NUMBER is not a bigint: {:?}", row[2]);
            };
            (country, id, rn)
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            (None, 6, 1),
            (Some(1), 1, 2),
            (Some(1), 5, 1),
            (Some(2), 2, 2),
            (Some(2), 4, 1),
            (Some(3), 3, 1),
            (Some(4), 9, 1),
        ]
    );

    // RANK and DENSE_RANK keep their gap/no-gap contract on ties, and NTILE
    // distributes the remainder to the first buckets.
    let ranked = run(
        &engine,
        "SELECT id, group_id, points, \
            RANK() OVER (PARTITION BY group_id ORDER BY points) AS rk, \
            DENSE_RANK() OVER (PARTITION BY group_id ORDER BY points) AS dr, \
            NTILE(2) OVER (PARTITION BY group_id ORDER BY points) AS tile \
         FROM score ORDER BY group_id, id",
    );
    let actual: Vec<(i32, i32, i32, i64, i64, i64)> = ranked
        .rows
        .iter()
        .map(|row| {
            let numbers: Vec<i64> = row
                .iter()
                .map(|value| match value {
                    SqlValue::Int(value) => i64::from(*value),
                    SqlValue::BigInt(value) => *value,
                    other => panic!("expected an integer, found {other:?}"),
                })
                .collect();
            (
                numbers[0] as i32,
                numbers[1] as i32,
                numbers[2] as i32,
                numbers[3],
                numbers[4],
                numbers[5],
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            (1, 1, 10, 1, 1, 1),
            (2, 1, 10, 1, 1, 1),
            (3, 1, 20, 3, 2, 2),
            (4, 2, 5, 1, 1, 1),
            (5, 2, 5, 1, 1, 2),
        ]
    );
}

#[test]
fn cte_is_statement_scoped() {
    let engine = fixture();

    // The same CTE may be referenced twice inside its statement.
    let reused = scalar(
        &engine,
        "WITH codes AS (SELECT code FROM airport) \
         SELECT COUNT(*) AS n FROM codes x JOIN codes y ON x.code = y.code",
    );
    assert_eq!(reused, SqlValue::Int(7));

    let outcome = engine.execute(
        &mut session(),
        "WITH big AS (SELECT id FROM flight WHERE amount > 100) \
         SELECT COUNT(*) AS n FROM big",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(2));

    // A later statement in the same session cannot see the CTE, even when it
    // is referenced twice at once.
    let outcome = engine.execute(
        &mut session(),
        "SELECT COUNT(*) AS n FROM big x JOIN big y ON x.id = y.id",
    );
    let error = outcome.error.expect("the CTE must be out of scope");
    assert_eq!(error.number, 208);
    assert!(error.message.contains("big"), "{}", error.message);

    // Even two statements in one batch do not share the binding.
    let outcome = engine.execute(
        &mut session(),
        "WITH big AS (SELECT id FROM flight WHERE amount > 100) SELECT COUNT(*) FROM big;\n\
         SELECT COUNT(*) FROM big;",
    );
    assert_eq!(outcome.result_sets.len(), 1);
    assert_eq!(outcome.error.expect("second reference fails").number, 208);

    // A recursive CTE terminates at MAXRECURSION and yields the anchor chain.
    let total = scalar(
        &engine,
        "WITH n AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM n WHERE i < 5) \
         SELECT SUM(i) AS total FROM n",
    );
    assert_eq!(total, SqlValue::Int(15));
}

#[test]
fn top_five() {
    let engine = fixture();
    let result = run(&engine, "SELECT TOP 5 id FROM flight ORDER BY id DESC");
    assert_eq!(result.rows.len(), 5);
    let ids: Vec<i64> = result
        .rows
        .iter()
        .map(|row| match row[0] {
            SqlValue::Int(id) => i64::from(id),
            ref other => panic!("expected int, found {other:?}"),
        })
        .collect();
    assert_eq!(ids, vec![10, 9, 8, 7, 6]);

    let ascending = run(&engine, "SELECT TOP 5 id FROM flight ORDER BY id");
    assert_eq!(strings(&ascending, 0), vec!["1", "2", "3", "4", "5"]);

    let all = run(&engine, "SELECT TOP 100 id FROM flight ORDER BY id");
    assert_eq!(all.rows.len(), 10);

    let half = run(&engine, "SELECT TOP 50 PERCENT id FROM flight ORDER BY id");
    assert_eq!(half.rows.len(), 5);

    // Zero rows is a valid TOP result: `TOP 0`, and a filter that matches
    // nothing, still carry the projected column metadata.
    let empty = run(&engine, "SELECT TOP 0 id, code FROM flight ORDER BY id");
    assert!(empty.rows.is_empty(), "TOP 0 must not invent a row");
    assert_eq!(empty.columns.len(), 2, "{:?}", empty.columns);
    assert_eq!(empty.columns[0].name, "id");
    assert_eq!(empty.columns[0].data_type, SqlType::Int);
    assert_eq!(empty.columns[1].name, "code");
    assert_eq!(empty.columns[1].data_type, SqlType::VarChar { length: 10 });

    let filtered = run(
        &engine,
        "SELECT TOP 5 id FROM flight WHERE id > 999 ORDER BY id",
    );
    assert!(
        filtered.rows.is_empty(),
        "no flight matches, so TOP must return zero rows"
    );
    assert_eq!(filtered.columns.len(), 1);
    assert_eq!(filtered.columns[0].name, "id");
    assert_eq!(filtered.columns[0].data_type, SqlType::Int);
}

#[test]
fn null_comparison_is_unknown() {
    let engine = fixture();
    for sql in [
        "SELECT COUNT(*) FROM airport WHERE country_id = NULL",
        "SELECT COUNT(*) FROM airport WHERE NOT (country_id = NULL)",
        "SELECT COUNT(*) FROM airport WHERE country_id <> country_id",
        "SELECT COUNT(*) FROM airport WHERE NULL = NULL",
        "SELECT COUNT(*) FROM airport WHERE NULL <> NULL",
    ] {
        assert_eq!(scalar(&engine, sql), SqlValue::Int(0), "{sql}");
    }
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM airport WHERE country_id IS NULL"
        ),
        SqlValue::Int(1)
    );

    // A NULL on either side of an equality join never matches, not even
    // another NULL.
    let null_key = scalar(
        &engine,
        "SELECT COUNT(*) FROM airport a JOIN airport b ON a.country_id = b.country_id \
         WHERE a.id = 6",
    );
    assert_eq!(null_key, SqlValue::Int(0));

    let null_foreign_key = scalar(
        &engine,
        "SELECT COUNT(*) FROM flight f JOIN airport a ON a.id = f.airport_id \
         WHERE f.airport_id IS NULL",
    );
    assert_eq!(null_foreign_key, SqlValue::Int(0));
}

#[test]
fn isnull_and_coalesce_follow_their_type_rules() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT ISNULL(CAST('7' AS varchar(10)), CAST(9 AS int)) AS isnull_text, \
                COALESCE(CAST('7' AS varchar(10)), CAST(9 AS int)) AS coalesce_int",
    );
    // ISNULL keeps its first argument's type, so the result stays text.
    // COALESCE applies type precedence, so int wins and '7' becomes the int 7.
    assert_eq!(result.columns[0].name, "isnull_text");
    assert_eq!(result.columns[0].data_type, SqlType::VarChar { length: 10 });
    assert_eq!(result.rows[0][0], SqlValue::String("7".to_owned()));
    assert_eq!(result.columns[1].name, "coalesce_int");
    assert_eq!(result.columns[1].data_type, SqlType::Int);
    assert_eq!(result.rows[0][1], SqlValue::Int(7));

    // Numeric precedence is asymmetric in the same way: COALESCE picks
    // decimal over int and converts the chosen value to decimal, while ISNULL
    // keeps the first argument's decimal type regardless of the replacement.
    let result = run(
        &engine,
        "SELECT COALESCE(CAST(1 AS int), CAST(2.5 AS decimal(10,2))) AS coalesced, \
                ISNULL(CAST(2.5 AS decimal(10,2)), CAST(1 AS int)) AS isnulled",
    );
    assert_eq!(
        result.columns[0].data_type,
        SqlType::Decimal {
            precision: 10,
            scale: 2
        }
    );
    assert_eq!(result.rows[0][0], SqlValue::Decimal(Decimal::from(1)));
    assert_eq!(
        result.columns[1].data_type,
        SqlType::Decimal {
            precision: 10,
            scale: 2
        }
    );
    assert_eq!(result.rows[0][1], SqlValue::Decimal(Decimal::new(25, 1)));
}

#[test]
fn order_by_collation() {
    let engine = fixture();
    let result = run(&engine, "SELECT name FROM airport ORDER BY name");
    assert_eq!(
        strings(&result, 0),
        vec![
            "Charles de Gaulle",
            "guarulhos",
            "Itu",
            "narita",
            "nowhere",
            "Orly",
            "Santiago",
        ]
    );

    let descending = run(&engine, "SELECT name FROM airport ORDER BY name DESC");
    assert_eq!(
        strings(&descending, 0),
        vec![
            "Santiago",
            "Orly",
            "nowhere",
            "narita",
            "Itu",
            "guarulhos",
            "Charles de Gaulle",
        ]
    );

    // Equality uses the same case-insensitive collation.
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM airport WHERE name = 'GUARULHOS'"
        ),
        SqlValue::Int(1)
    );

    // The collation key is CP1252, not Unicode: `Á` folds to the CP1252 byte
    // 0xC1, so accented names sort after ASCII `Z`, and case folding still
    // applies to them. Accents stay significant (divergence 5: accent
    // insensitivity is wave 2).
    engine
        .catalog_mut()
        .database_mut("demo")
        .expect("demo database")
        .insert_table(table(
            "collation_word",
            vec![int("id"), varchar("label", 20)],
            vec![
                vec![v(1), s("agua")],
                vec![v(2), s("eagle")],
                vec![v(3), s("zebra")],
                vec![v(4), s("Água")],
                vec![v(5), s("Ébano")],
                vec![v(6), s("Über")],
            ],
        ));
    let result = run(&engine, "SELECT label FROM collation_word ORDER BY label");
    assert_eq!(
        strings(&result, 0),
        vec!["agua", "eagle", "zebra", "Água", "Ébano", "Über"]
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM collation_word WHERE label = 'água'"
        ),
        SqlValue::Int(1),
        "case folding must map á to the CP1252 byte for Á"
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM collation_word WHERE label = 'agua'"
        ),
        SqlValue::Int(1),
        "an accent is significant: 'agua' and 'Água' are different keys"
    );
}

#[test]
fn five_table_fixture() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT c.name AS country, \
                COUNT(p.id) AS passengers, \
                SUM(f.amount) AS revenue, \
                ROW_NUMBER() OVER (ORDER BY SUM(f.amount) DESC) AS rn \
         FROM country c \
         JOIN airport a ON a.country_id = c.id \
         JOIN flight f ON f.airport_id = a.id \
         JOIN fare fr ON fr.flight_id = f.id \
         LEFT JOIN passenger p ON p.flight_id = f.id \
         GROUP BY c.name \
         ORDER BY rn",
    );
    let actual: Vec<(String, i64, String, i64)> = result
        .rows
        .iter()
        .map(|row| {
            let passengers = match row[1] {
                SqlValue::Int(value) => i64::from(value),
                ref other => panic!("COUNT is not an int: {other:?}"),
            };
            let SqlValue::BigInt(rn) = row[3] else {
                panic!("ROW_NUMBER is not a bigint: {:?}", row[3]);
            };
            (
                row[0].to_display_string(),
                passengers,
                row[2].to_display_string(),
                rn,
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("Brazil".to_owned(), 6, "501.00".to_owned(), 1),
            ("France".to_owned(), 1, "350.50".to_owned(), 2),
        ]
    );

    let having = run(
        &engine,
        "SELECT c.name AS country, SUM(f.amount) AS revenue \
         FROM country c \
         JOIN airport a ON a.country_id = c.id \
         JOIN flight f ON f.airport_id = a.id \
         JOIN fare fr ON fr.flight_id = f.id \
         LEFT JOIN passenger p ON p.flight_id = f.id \
         GROUP BY c.name HAVING SUM(f.amount) > 400.00",
    );
    assert_eq!(strings(&having, 0), vec!["Brazil"]);
    assert_eq!(strings(&having, 1), vec!["501.00"]);
}

#[test]
fn set_operations() {
    let engine = fixture();
    let union = run(
        &engine,
        "SELECT code FROM airport WHERE country_id = 1 \
         UNION SELECT code FROM airport WHERE country_id = 2 \
         ORDER BY code",
    );
    assert_eq!(strings(&union, 0), vec!["CDG", "GRU", "ITU", "ORY"]);

    let union_all = run(
        &engine,
        "SELECT code FROM airport WHERE country_id = 1 \
         UNION ALL SELECT code FROM airport WHERE country_id = 1 \
         ORDER BY code",
    );
    assert_eq!(strings(&union_all, 0), vec!["GRU", "GRU", "ITU", "ITU"]);

    let intersect = run(
        &engine,
        "SELECT country_id FROM airport WHERE country_id IS NOT NULL \
         INTERSECT SELECT id FROM country WHERE name = 'Brazil'",
    );
    assert_eq!(strings(&intersect, 0), vec!["1"]);

    let except = run(
        &engine,
        "SELECT id FROM country \
         EXCEPT SELECT country_id FROM airport WHERE country_id IS NOT NULL \
         ORDER BY id",
    );
    assert_eq!(strings(&except, 0), vec!["5"]);

    // NULL forms its own equivalence class for set deduplication.
    let nulls = run(
        &engine,
        "SELECT country_id FROM airport UNION SELECT country_id FROM airport ORDER BY country_id",
    );
    assert_eq!(nulls.rows.len(), 5);
    assert!(nulls.rows[0][0].is_null());
}

#[test]
fn join_kinds() {
    let engine = fixture();
    let left = run(
        &engine,
        "SELECT c.id, a.id FROM country c LEFT JOIN airport a ON a.country_id = c.id \
         ORDER BY c.id, a.id",
    );
    let actual: Vec<(i32, Option<i32>)> = left
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(country) = row[0] else {
                panic!("country id is not an int");
            };
            let airport = match row[1] {
                SqlValue::Null => None,
                SqlValue::Int(value) => Some(value),
                ref other => panic!("airport id is not an int: {other:?}"),
            };
            (country, airport)
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            (1, Some(1)),
            (1, Some(5)),
            (2, Some(2)),
            (2, Some(4)),
            (3, Some(3)),
            (4, Some(9)),
            (5, None),
        ]
    );

    // Airport 6 has a NULL country_id, so it is retained only by RIGHT/FULL.
    let right = run(
        &engine,
        "SELECT c.id, a.id FROM country c RIGHT JOIN airport a ON a.country_id = c.id \
         ORDER BY c.id, a.id",
    );
    let null_left: Vec<i32> = right
        .rows
        .iter()
        .filter(|row| row[0].is_null())
        .map(|row| match row[1] {
            SqlValue::Int(value) => value,
            ref other => panic!("airport id is not an int: {other:?}"),
        })
        .collect();
    assert_eq!(null_left, vec![6]);
    assert_eq!(right.rows.len(), 7);

    let full = run(
        &engine,
        "SELECT c.id, a.id FROM country c FULL JOIN airport a ON a.country_id = c.id \
         ORDER BY c.id, a.id",
    );
    assert_eq!(full.rows.len(), 8);
    assert!(
        full.rows
            .iter()
            .any(|row| row[0].is_null() && matches!(row[1], SqlValue::Int(6)))
    );
    assert!(
        full.rows
            .iter()
            .any(|row| matches!(row[0], SqlValue::Int(5)) && row[1].is_null())
    );

    let cross = scalar(&engine, "SELECT COUNT(*) FROM country CROSS JOIN airport");
    assert_eq!(cross, SqlValue::Int(35));
}

#[test]
fn narrow_and_wide_lookups_preserve_ambiguity_and_qualifiers() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for width in [1, 40] {
        let fields = (1..width)
            .map(|i| format!(", {i} AS c{i}"))
            .collect::<String>();
        let from = format!("FROM (SELECT 1 AS [Nóme]{fields}) a CROSS JOIN (SELECT 2 AS [NÓME]) b");
        let result = run(&engine, &format!("SELECT b.[nóme], a.[nÓme] {from}"));
        assert_eq!(result.rows, [vec![v(2), v(1)]]);
        let ambiguous = engine.execute(&mut session, &format!("SELECT [nóme] {from}"));
        assert_eq!(ambiguous.error.unwrap().number, 209);
    }
}

#[test]
fn star_distinct_and_qualified_names() {
    let engine = fixture();
    let all = run(&engine, "SELECT * FROM country ORDER BY id");
    assert_eq!(all.columns.len(), 2);
    assert_eq!(all.columns[0].name, "id");
    assert_eq!(all.columns[1].name, "name");
    assert_eq!(all.rows.len(), 5);

    let qualified = run(
        &engine,
        "SELECT dbo.airport.code AS code FROM dbo.airport \
         WHERE dbo.airport.id = 1",
    );
    assert_eq!(strings(&qualified, 0), vec!["GRU"]);

    let distinct = run(
        &engine,
        "SELECT DISTINCT country_id FROM airport ORDER BY country_id",
    );
    assert_eq!(distinct.rows.len(), 5);
    assert!(distinct.rows[0][0].is_null());
    assert_eq!(strings(&distinct, 0)[1..], ["1", "2", "3", "4"]);
}

#[test]
fn maximum_key_survives_out_of_order_appends_replacements_and_rollback() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for (statement, expected) in [
        ("CREATE TABLE ids (id int PRIMARY KEY)", 1),
        ("INSERT INTO ids VALUES (5),(1)", 6),
        ("INSERT INTO ids VALUES (3)", 6),
        ("BEGIN TRAN; INSERT INTO ids VALUES (10)", 11),
        ("ROLLBACK TRAN", 6),
        ("UPDATE ids SET id=2 WHERE id=5", 4),
        ("DELETE FROM ids WHERE id=3", 3),
        ("TRUNCATE TABLE ids", 1),
    ] {
        let outcome = engine.execute(&mut session, statement);
        assert!(outcome.error.is_none(), "{statement}: {:?}", outcome.error);
        let next = engine.execute(&mut session, "SELECT ISNULL(MAX(id), 0) + 1 FROM ids");
        assert_eq!(next.result_sets[0].rows, [vec![v(expected)]], "{statement}");
    }
}

#[test]
fn aggregate_functions() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT flight_id, COUNT(*) AS n, MIN(amount) AS lo, MAX(amount) AS hi, \
                AVG(amount) AS average \
         FROM fare GROUP BY flight_id ORDER BY flight_id",
    );
    assert_eq!(strings(&result, 1), vec!["2", "2", "1", "2"]);
    assert_eq!(
        strings(&result, 2),
        vec!["10.25", "0.90", "100.00", "16.67"]
    );
    assert_eq!(
        strings(&result, 3),
        vec!["20.25", "5.10", "100.00", "33.33"]
    );
    assert_eq!(
        strings(&result, 4),
        vec!["15.250000", "3.000000", "100.000000", "25.000000"]
    );
    assert_eq!(
        result.columns[4].data_type,
        SqlType::Decimal {
            precision: 38,
            scale: 6
        }
    );

    // AVG over an integer column is an integer, as SQL Server truncates it.
    assert_eq!(
        scalar(&engine, "SELECT AVG(id) AS average FROM fare"),
        SqlValue::Int(4)
    );
}

#[test]
fn predicates_and_correlated_subqueries() {
    let engine = fixture();
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM airport WHERE id BETWEEN 2 AND 5"
        ),
        SqlValue::Int(4)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM airport WHERE code IN ('GRU', 'CDG')"
        ),
        SqlValue::Int(2)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM airport WHERE name LIKE '%ar%'"
        ),
        SqlValue::Int(3)
    );

    let labels = run(
        &engine,
        "SELECT CASE WHEN id = 1 THEN 'one' WHEN id = 2 THEN 'two' ELSE 'other' END AS label \
         FROM airport WHERE id <= 3 ORDER BY id",
    );
    assert_eq!(strings(&labels, 0), vec!["one", "two", "other"]);

    // A scalar subquery correlates with the outer row and aggregates one value.
    let counts = run(
        &engine,
        "SELECT c.name AS country, \
                (SELECT COUNT(*) FROM airport a WHERE a.country_id = c.id) AS airports \
         FROM country c ORDER BY c.name",
    );
    let actual: Vec<(String, i32)> = counts
        .rows
        .iter()
        .map(|row| match row[1] {
            SqlValue::Int(count) => (row[0].to_display_string(), count),
            ref other => panic!("count is not an int: {other:?}"),
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("Brazil".to_owned(), 2),
            ("Chile".to_owned(), 1),
            ("France".to_owned(), 2),
            ("Japan".to_owned(), 1),
            ("Peru".to_owned(), 0),
        ]
    );

    let exists = run(
        &engine,
        "SELECT c.name AS country FROM country c \
         WHERE EXISTS (SELECT 1 FROM airport a WHERE a.country_id = c.id AND a.code = 'CDG') \
         ORDER BY c.name",
    );
    assert_eq!(strings(&exists, 0), vec!["France"]);

    // ORDER BY may reference a source column that is not projected; the
    // collation sorts the NULL country first and the codes within each one.
    let ordered = run(
        &engine,
        "SELECT code FROM airport ORDER BY country_id, code",
    );
    assert_eq!(
        strings(&ordered, 0),
        vec!["XXX", "GRU", "ITU", "CDG", "ORY", "NRT", "SCL"]
    );
}

// ---------------------------------------------------------------------------
// Hash join
//
// Equi-joins take a hash path over the provable equality keys of the `ON`
// clause; every candidate is still checked against the whole predicate. These
// tests pin the semantics the fast path must not change: row order, `NULL`
// keys, composite keys with a residual filter, and values that compare equal
// across widths (int/bigint, date/datetime) hashing to one key.
// ---------------------------------------------------------------------------

fn hash_join_fixture() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").expect("demo database");
    database.insert_table(table(
        "left_row",
        vec![int("id"), nullable_int("grp"), varchar("name", 30)],
        vec![
            vec![v(1), v(1), s("a")],
            vec![v(2), v(1), s("b")],
            vec![v(3), v(2), s("c")],
            vec![v(4), SqlValue::Null, s("d")],
        ],
    ));
    database.insert_table(table(
        "right_row",
        vec![
            int("id"),
            nullable_int("grp"),
            varchar("name", 30),
            varchar("note", 4),
        ],
        vec![
            vec![v(10), v(1), s("a"), s("x")],
            vec![v(11), v(1), s("b"), s("x")],
            vec![v(12), v(2), s("c"), s("y")],
            vec![v(13), v(2), s("z"), s("z")],
            vec![v(14), SqlValue::Null, s("a"), s("n")],
        ],
    ));
    database.insert_table(table(
        "wide_key",
        vec![
            Column::not_null("id", SqlType::Int),
            Column::not_null("key_value", SqlType::BigInt),
        ],
        vec![
            vec![v(1), SqlValue::BigInt(7)],
            vec![v(2), SqlValue::BigInt(8)],
        ],
    ));
    database.insert_table(table(
        "narrow_key",
        vec![
            Column::not_null("id", SqlType::Int),
            Column::not_null("key_value", SqlType::Int),
        ],
        vec![vec![v(20), v(7)], vec![v(21), v(9)]],
    ));
    database.insert_table(table(
        "day_key",
        vec![
            Column::not_null("id", SqlType::Int),
            Column::not_null("key_value", SqlType::Date),
        ],
        vec![
            vec![
                v(1),
                SqlValue::Date(chrono::NaiveDate::from_ymd_opt(2024, 5, 6).expect("date")),
            ],
            vec![
                v(2),
                SqlValue::Date(chrono::NaiveDate::from_ymd_opt(2024, 5, 7).expect("date")),
            ],
        ],
    ));
    database.insert_table(table(
        "timestamp_key",
        vec![
            Column::not_null("id", SqlType::Int),
            Column::not_null("key_value", SqlType::DateTime2 { scale: 7 }),
        ],
        vec![
            vec![
                v(30),
                SqlValue::DateTime(
                    chrono::NaiveDate::from_ymd_opt(2024, 5, 6)
                        .expect("date")
                        .and_hms_opt(0, 0, 0)
                        .expect("midnight"),
                ),
            ],
            vec![
                v(31),
                SqlValue::DateTime(
                    chrono::NaiveDate::from_ymd_opt(2024, 5, 6)
                        .expect("date")
                        .and_hms_opt(13, 30, 0)
                        .expect("time"),
                ),
            ],
        ],
    ));
    Engine::with_catalog(catalog)
}

#[test]
fn hash_join_keeps_row_order_and_null_keys() {
    let engine = hash_join_fixture();
    let inner = run(
        &engine,
        "SELECT l.id, r.id FROM left_row l JOIN right_row r ON l.grp = r.grp",
    );
    let pairs: Vec<(i32, i32)> = inner
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(left) = row[0] else {
                panic!("left id is not an int: {:?}", row[0]);
            };
            let SqlValue::Int(right) = row[1] else {
                panic!("right id is not an int: {:?}", row[1]);
            };
            (left, right)
        })
        .collect();
    // Left-major, right in source order, and neither NULL key matches.
    assert_eq!(
        pairs,
        vec![(1, 10), (1, 11), (2, 10), (2, 11), (3, 12), (3, 13)]
    );

    let left = run(
        &engine,
        "SELECT l.id, r.id FROM left_row l LEFT JOIN right_row r ON l.grp = r.grp",
    );
    let pairs: Vec<(i32, Option<i32>)> = left
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(left) = row[0] else {
                panic!("left id is not an int: {:?}", row[0]);
            };
            let right = match row[1] {
                SqlValue::Null => None,
                SqlValue::Int(value) => Some(value),
                ref other => panic!("right id is not an int: {other:?}"),
            };
            (left, right)
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            (1, Some(10)),
            (1, Some(11)),
            (2, Some(10)),
            (2, Some(11)),
            (3, Some(12)),
            (3, Some(13)),
            (4, None),
        ]
    );
}

#[test]
fn hash_join_composes_keys_with_a_residual_filter() {
    let engine = hash_join_fixture();
    let result = run(
        &engine,
        "SELECT l.id, r.id FROM left_row l JOIN right_row r \
         ON l.grp = r.grp AND l.name = r.name AND r.note = 'x'",
    );
    let pairs: Vec<(i32, i32)> = result
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(left) = row[0] else {
                panic!("left id is not an int: {:?}", row[0]);
            };
            let SqlValue::Int(right) = row[1] else {
                panic!("right id is not an int: {:?}", row[1]);
            };
            (left, right)
        })
        .collect();
    assert_eq!(pairs, vec![(1, 10), (2, 11)]);
}

#[test]
fn hash_join_matches_values_that_compare_across_widths() {
    let engine = hash_join_fixture();
    // `compare_values` coerces numerics, so the hash key must too.
    let numeric = run(
        &engine,
        "SELECT w.id, n.id FROM wide_key w JOIN narrow_key n ON w.key_value = n.key_value",
    );
    assert_eq!(strings(&numeric, 0), vec!["1"]);
    assert_eq!(strings(&numeric, 1), vec!["20"]);

    // A `date` equals the `datetime` at midnight.
    let temporal = run(
        &engine,
        "SELECT d.id, t.id FROM day_key d JOIN timestamp_key t ON d.key_value = t.key_value",
    );
    assert_eq!(strings(&temporal, 0), vec!["1"]);
    assert_eq!(strings(&temporal, 1), vec!["30"]);
}

#[test]
fn hash_join_honours_an_explicit_collation() {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").expect("demo database");
    database.insert_table(table(
        "accented",
        vec![int("id"), varchar("name", 30)],
        vec![vec![v(1), s("Água")]],
    ));
    database.insert_table(table(
        "plain",
        vec![int("id"), varchar("name", 30)],
        vec![vec![v(10), s("agua")]],
    ));
    let engine = Engine::with_catalog(catalog);

    let unchanged = run(
        &engine,
        "SELECT a.id FROM accented a JOIN plain p ON a.name = p.name",
    );
    assert!(unchanged.rows.is_empty());

    // Accent-insensitive equality is a different relation, so the pair must
    // not be dropped by a hash key built from the default collation.
    let accented = run(
        &engine,
        "SELECT a.id FROM accented a JOIN plain p \
         ON a.name COLLATE Latin1_General_CI_AI = p.name",
    );
    assert_eq!(strings(&accented, 0), vec!["1"]);
}

#[test]
fn concat_treats_null_as_empty() {
    let engine = Engine::new();
    assert_eq!(
        scalar(&engine, "SELECT CONCAT('a', NULL, 1, 'b')"),
        SqlValue::String("a1b".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT CONCAT(NULL, NULL)"),
        SqlValue::String(String::new())
    );
    // `+` keeps `CONCAT_NULL_YIELDS_NULL` semantics: a NULL poisons the whole
    // expression, which is the difference the corpus relies on.
    assert_eq!(scalar(&engine, "SELECT 'a' + NULL + 'b'"), SqlValue::Null);
}

#[test]
fn nullif_turns_an_equal_pair_into_null() {
    let engine = Engine::new();
    assert_eq!(scalar(&engine, "SELECT NULLIF('a', 'a')"), SqlValue::Null);
    assert_eq!(
        scalar(&engine, "SELECT NULLIF('a', 'b')"),
        SqlValue::String("a".to_owned())
    );
    assert_eq!(scalar(&engine, "SELECT NULLIF(NULL, 'b')"), SqlValue::Null);
    // The corpus normalises blank text with `COALESCE(NULLIF(RTRIM(x), ''), …)`.
    assert_eq!(
        scalar(
            &engine,
            "SELECT COALESCE(NULLIF(RTRIM('   '), ''), 'fallback')"
        ),
        SqlValue::String("fallback".to_owned())
    );
}

#[test]
fn text_helpers_match_sql_server() {
    let engine = Engine::new();
    let string = |value: &str| SqlValue::String(value.to_owned());

    assert_eq!(
        scalar(&engine, "SELECT REPLACE('a-b-c', '-', '+')"),
        string("a+b+c")
    );
    // The default collation is case-insensitive, so REPLACE folds case.
    assert_eq!(
        scalar(&engine, "SELECT REPLACE('aAa', 'a', 'b')"),
        string("bbb")
    );
    assert_eq!(
        scalar(&engine, "SELECT REPLACE('abc', '', 'x')"),
        string("abc")
    );
    assert_eq!(
        scalar(&engine, "SELECT REPLACE(NULL, 'a', 'b')"),
        SqlValue::Null
    );

    assert_eq!(
        scalar(&engine, "SELECT STUFF('abcdef', 2, 3, 'XY')"),
        string("aXYef")
    );
    assert_eq!(
        scalar(&engine, "SELECT STUFF('abc', 0, 1, 'X')"),
        SqlValue::Null
    );

    assert_eq!(
        scalar(&engine, "SELECT CHARINDEX('cd', 'abcdef')"),
        SqlValue::Int(3)
    );
    assert_eq!(
        scalar(&engine, "SELECT CHARINDEX('z', 'abcdef')"),
        SqlValue::Int(0)
    );
    assert_eq!(
        scalar(&engine, "SELECT CHARINDEX('a', 'abcabc', 2)"),
        SqlValue::Int(4)
    );
}

#[test]
fn character_and_repeat_helpers() {
    let engine = Engine::new();
    let string = |value: &str| SqlValue::String(value.to_owned());

    assert_eq!(scalar(&engine, "SELECT CHAR(65)"), string("A"));
    assert_eq!(scalar(&engine, "SELECT CHAR(300)"), SqlValue::Null);
    assert_eq!(scalar(&engine, "SELECT ASCII('A')"), SqlValue::Int(65));
    assert_eq!(scalar(&engine, "SELECT REVERSE('abc')"), string("cba"));
    assert_eq!(
        scalar(&engine, "SELECT REPLICATE('ab', 3)"),
        string("ababab")
    );
    assert_eq!(scalar(&engine, "SELECT SPACE(2) + 'x'"), string("  x"));
    assert_eq!(
        scalar(&engine, "SELECT DATALENGTH('abc')"),
        SqlValue::Int(3)
    );
    assert_eq!(
        scalar(&engine, "SELECT ISNUMERIC('12.5')"),
        SqlValue::Bit(true)
    );
    assert_eq!(
        scalar(&engine, "SELECT ISNUMERIC('x')"),
        SqlValue::Bit(false)
    );
}

#[test]
fn date_functions_follow_sql_server() {
    let engine = Engine::new();
    let date = |value: &str| SqlValue::String(value.to_owned());

    assert_eq!(
        scalar(
            &engine,
            "SELECT DATEPART(day, DATEADD(day, 1, CONVERT(datetime, '2024-02-28')))"
        ),
        SqlValue::Int(29)
    );
    // 2024 is a leap year, so 31 January plus one month is 29 February.
    assert_eq!(
        scalar(
            &engine,
            "SELECT DATEPART(day, DATEADD(month, 1, CONVERT(datetime, '2024-01-31')))"
        ),
        SqlValue::Int(29)
    );
    assert_eq!(
        scalar(&engine, "SELECT DATEDIFF(day, '2024-02-28', '2024-03-01')"),
        SqlValue::Int(2)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT DATEDIFF(month, '2024-01-31', '2024-02-01')"
        ),
        SqlValue::Int(1)
    );
    assert_eq!(
        scalar(&engine, "SELECT DATEPART(weekday, '2024-05-06')"),
        SqlValue::Int(2)
    );
    assert_eq!(
        scalar(&engine, "SELECT YEAR('2024-05-06')"),
        SqlValue::Int(2024)
    );
    assert_eq!(
        scalar(&engine, "SELECT MONTH('2024-05-06')"),
        SqlValue::Int(5)
    );
    assert_eq!(
        scalar(&engine, "SELECT DAY('2024-05-06')"),
        SqlValue::Int(6)
    );
    assert_eq!(
        scalar(&engine, "SELECT DATENAME(month, '2024-05-06')"),
        date("May")
    );
    assert_eq!(
        scalar(&engine, "SELECT DATEDIFF(day, NULL, '2024-05-06')"),
        SqlValue::Null
    );
}

#[test]
fn times_convert_and_anchor_at_1900() {
    let engine = Engine::new();
    assert_eq!(
        scalar(
            &engine,
            "SELECT DATEDIFF(MINUTE, CONVERT(TIME, '00:00'), CONVERT(TIME, '15:00'))"
        ),
        SqlValue::Int(900)
    );
    // Arithmetic on a time anchors it at 1900-01-01, as SQL Server does.
    assert_eq!(
        scalar(
            &engine,
            "SELECT DATEPART(hour, DATEADD(MINUTE, 900, CONVERT(DATETIME, '1900-01-01', 20)))"
        ),
        SqlValue::Int(15)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT CONVERT(VARCHAR(5), CONVERT(TIME, '07:05'))"
        ),
        SqlValue::String("07:05".to_owned())
    );
}

#[test]
fn offset_can_name_a_derived_table_before_order_by() {
    let result = run(
        &Engine::new(),
        "SELECT offset.n FROM (VALUES (-1),(0),(1)) offset(n)
        WHERE offset.n >= 0 ORDER BY offset.n OFFSET 1 ROWS",
    );
    assert_eq!(result.rows, [vec![SqlValue::Int(1)]]);
    let result = run(
        &Engine::new(),
        "SELECT DATEADD(day, offset.n, CAST('20260101' AS datetime))
        FROM (VALUES (-1),(0),(1)) offset(n)",
    );
    assert_eq!(result.rows.len(), 3);
}

#[test]
fn convert_preserves_window_rank() {
    let result = run(
        &Engine::new(),
        "SELECT CONVERT(varchar(11), DENSE_RANK() OVER (ORDER BY t.n))
        FROM (VALUES (2),(2),(1)) t(n) ORDER BY t.n",
    );
    assert_eq!(
        result.rows,
        ["1", "2", "2"].map(|s| vec![SqlValue::String(s.into())])
    );
}

#[test]
fn offset_fetch_pages_an_ordered_result() {
    // TypeORM paginates with `ORDER BY … OFFSET n ROWS FETCH NEXT m ROWS ONLY`.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.items (id int NOT NULL PRIMARY KEY) \
         INSERT INTO dbo.items (id) VALUES (1), (2), (3), (4), (5)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT id FROM dbo.items ORDER BY id OFFSET 2 ROWS FETCH NEXT 2 ROWS ONLY",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(3)], vec![SqlValue::Int(4)]]
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT id FROM dbo.items ORDER BY id OFFSET 4 ROWS FETCH NEXT 10 ROWS ONLY",
    );
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(5)]]);
}

#[test]
fn iso8601_with_a_zone_converts_to_utc() {
    // A driver binds dates as `2024-01-01T00:00:00Z`.
    let engine = Engine::new();
    assert_eq!(
        scalar(
            &engine,
            "SELECT CONVERT(VARCHAR(19), CAST('2024-01-01T00:00:00Z' AS DATETIME), 120)"
        ),
        SqlValue::String("2024-01-01 00:00:00".to_owned())
    );
    // An explicit offset is a 245, exactly as SQL Server reports.
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CAST('2024-01-01T03:00:00+03:00' AS DATETIME)",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(245));
}

#[test]
fn date_truncation_idiom_works() {
    // `DATEADD(day, DATEDIFF(day, 0, @dt), 0)` truncates to midnight.
    let engine = Engine::new();
    assert_eq!(
        scalar(
            &engine,
            "SELECT CONVERT(VARCHAR(19), DATEADD(day, DATEDIFF(day, 0, CONVERT(datetime, '2024-05-06 13:30:00')), 0), 120)"
        ),
        SqlValue::String("2024-05-06 00:00:00".to_owned())
    );
}

#[test]
fn convert_styles_render_the_value() {
    let engine = Engine::new();
    let string = |value: &str| SqlValue::String(value.to_owned());
    let value = "CONVERT(datetime, '2033-05-20 13:45:06.789')";

    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT CONVERT(varchar(8), {value}, 108)")
        ),
        string("13:45:06")
    );
    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT CONVERT(varchar(19), {value}, 120)")
        ),
        string("2033-05-20 13:45:06")
    );
    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT CONVERT(varchar(10), {value}, 23)")
        ),
        string("2033-05-20")
    );
    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT CONVERT(varchar(8), {value}, 112)")
        ),
        string("20330520")
    );
    // A style on a non-character target keeps the plain conversion.
    assert_eq!(
        scalar(&engine, "SELECT DAY(CONVERT(datetime, '2033-05-20', 120))"),
        SqlValue::Int(20)
    );
}

#[test]
fn offset_and_fetch_accept_parameters_at_runtime() {
    // The query executor evaluates the two window expressions per statement.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.rows (id int NOT NULL PRIMARY KEY) \
         INSERT INTO dbo.rows (id) VALUES (1), (2), (3), (4)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "DECLARE @skip int = 1, @take int = 2 \
         SELECT id FROM dbo.rows ORDER BY id OFFSET @skip ROWS FETCH NEXT @take ROWS ONLY",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(2)], vec![SqlValue::Int(3)]]
    );
}

#[test]
fn comma_joins_push_where_predicates() {
    // T-SQL's old join style: `FROM a, b WHERE a.id = b.id`. The predicate has
    // to drive a hash join, not a cartesian product.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.left_rows (id int NOT NULL PRIMARY KEY, name varchar(10) NOT NULL) \
         CREATE TABLE dbo.right_rows (id int NOT NULL PRIMARY KEY, note varchar(10) NOT NULL) \
         INSERT INTO dbo.left_rows (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c') \
         INSERT INTO dbo.right_rows (id, note) VALUES (2, 'x'), (3, 'y'), (4, 'z')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT l.id, r.note FROM dbo.left_rows l, dbo.right_rows r \
         WHERE l.id = r.id AND r.note <> 'y' ORDER BY l.id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(i32, String)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::Int(id), SqlValue::String(note)) => (*id, note.clone()),
            other => panic!("comma join returned {other:?}"),
        })
        .collect();
    assert_eq!(rows, vec![(2, "x".to_owned())]);

    // A predicate that only filters one side still applies.
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM dbo.left_rows l, dbo.right_rows r \
         WHERE l.id = r.id AND l.name = 'c'",
    );
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));

    // A predicate over three comma-separated tables still resolves.
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM dbo.left_rows a, dbo.right_rows b, dbo.left_rows c \
         WHERE a.id = b.id AND b.id = c.id",
    );
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(2));
}

#[test]
fn pivot_turns_a_column_into_columns() {
    // A report procedure pivots its daily rows this way.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.hours (driver int NOT NULL, day varchar(3) NOT NULL, amount int NOT NULL) \
         INSERT INTO dbo.hours (driver, day, amount) VALUES \
             (1, 'MON', 2), (1, 'MON', 3), (1, 'TUE', 4), (2, 'MON', 5)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT driver, [MON], [TUE] FROM ( \
             SELECT driver, day, amount FROM dbo.hours \
         ) AS src \
         PIVOT (SUM(amount) FOR day IN ([MON], [TUE])) AS p \
         ORDER BY driver",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], SqlValue::Int(1));
    assert_eq!(rows[0][1].to_display_string(), "5");
    assert_eq!(rows[0][2].to_display_string(), "4");
    assert_eq!(rows[1][0], SqlValue::Int(2));
    assert_eq!(rows[1][1].to_display_string(), "5");
    // A driver with no Tuesday keeps NULL, not zero.
    assert_eq!(rows[1][2], SqlValue::Null);

    // COUNT(*) counts the pivoted rows. The source must project only the
    // columns the pivot needs: `amount` would otherwise join the grouping key,
    // exactly as it does in SQL Server.
    let outcome = engine.execute(
        &mut session,
        "SELECT driver, [MON] FROM ( \
             SELECT driver, day FROM dbo.hours \
         ) AS src \
         PIVOT (COUNT(*) FOR day IN ([MON])) AS p ORDER BY driver",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(2)],
            vec![SqlValue::Int(2), SqlValue::Int(1)],
        ]
    );
}

#[test]
fn dates_compare_against_string_literals() {
    // SQL Server gives date/time precedence over varchar, so the literal is
    // converted. `CAST(d AS DATE) = '2033-05-20'` is a common filter.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for sql in [
        "SELECT CAST(CAST('2033-05-20T00:00:00' AS datetime) AS date) = '2033-05-20'",
        "SELECT CAST('2033-05-20' AS date) = '2033-05-20'",
        "SELECT CAST('2033-05-20T13:45:00' AS datetime) = '2033-05-20T13:45:00'",
        "SELECT CAST('13:45:00' AS time) = '13:45:00'",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
        assert_eq!(
            outcome.result_sets[0].rows[0][0],
            SqlValue::Bit(true),
            "{sql}"
        );
    }

    // A timestamp that does not match the date literal stays false.
    let outcome = engine.execute(
        &mut session,
        "SELECT CAST('2033-05-21' AS date) = '2033-05-20'",
    );
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Bit(false));
}

#[test]
fn abs_keeps_the_integer_type() {
    // The report queries project `ABS(DATEDIFF(...))`; returning a Decimal
    // made the wire column `int` carry a decimal value.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT ABS(DATEDIFF(MINUTE, CAST('2024-01-01' AS datetime), CAST('2024-01-02' AS datetime))) AS minutes",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].columns[0].data_type, SqlType::Int);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1440));
}

#[test]
fn sys_dm_exec_requests_lists_an_active_wait() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let _active = noelle_engine::activity::ActiveGuard::new(
        u64::MAX - 7,
        7,
        noelle_engine::catalog::metadata::database_id("demo"),
        "WAITFOR",
        "WAITFOR DELAY '00:00:01'",
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT session_id, command, database_id FROM sys.dm_exec_requests",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::Int(7),
            SqlValue::String("WAITFOR".to_owned()),
            SqlValue::Int(noelle_engine::catalog::metadata::database_id("demo")),
        ]]
    );

    // `DB_ID()` is the id the DMV reports for this database.
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.dm_exec_requests WHERE database_id = DB_ID() AND command = 'WAITFOR'",
    );
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));

    // A cancel poll reads the waiting batch through the sql_handle it holds.
    let outcome = engine.execute(
        &mut session,
        "SELECT t.text FROM sys.dm_exec_requests r \
         CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t \
         WHERE r.session_id = 7",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String(
            "WAITFOR DELAY '00:00:01'".to_owned()
        )]]
    );
}

#[test]
fn string_split_and_values_are_relations() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    let outcome = engine.execute(
        &mut session,
        "SELECT value FROM STRING_SPLIT('a,b,c', ',') WHERE value <> 'b' ORDER BY value",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::String("a".to_owned())],
            vec![SqlValue::String("c".to_owned())],
        ]
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT v.n, v.s FROM (VALUES (2, 'b'), (1, 'a')) AS v(n, s) ORDER BY v.n",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::String("a".to_owned())],
            vec![SqlValue::Int(2), SqlValue::String("b".to_owned())],
        ]
    );
}

#[test]
fn openjson_walks_arrays_and_objects() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    let outcome = engine.execute(&mut session, "SELECT value FROM OPENJSON('[10, 20]')");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::String("10".to_owned())],
            vec![SqlValue::String("20".to_owned())],
        ]
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT j.a, j.b FROM OPENJSON('[{\"a\": 1, \"b\": \"x\"}, {\"a\": 2, \"b\": \"y\"}]') \
         WITH (a INT '$.a', b NVARCHAR(10) '$.b') AS j ORDER BY j.a",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::String("x".to_owned())],
            vec![SqlValue::Int(2), SqlValue::String("y".to_owned())],
        ]
    );

    // Positions read arrays nested inside the element.
    let outcome = engine.execute(
        &mut session,
        "SELECT j.orig, j.dest FROM OPENJSON('[[1, 2], [3, 4]]') \
         WITH (orig INT '$[0]', dest INT '$[1]') AS j ORDER BY j.orig",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(2)],
            vec![SqlValue::Int(3), SqlValue::Int(4)],
        ]
    );
}

#[test]
fn for_json_path_serialises_rows() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.json_rows (id int NOT NULL, name varchar(10) NULL) \
         INSERT INTO dbo.json_rows (id, name) VALUES (1, 'ada'), (2, NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT (SELECT id, name FROM dbo.json_rows ORDER BY id FOR JSON PATH) AS document",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let SqlValue::String(text) = &outcome.result_sets[0].rows[0][0] else {
        panic!(
            "expected JSON text, found {:?}",
            outcome.result_sets[0].rows
        );
    };
    let parsed: serde_json::Value = serde_json::from_str(text).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!([{ "id": 1, "name": "ada" }, { "id": 2 }])
    );

    // INCLUDE_NULL_VALUES keeps null members.
    let outcome = engine.execute(
        &mut session,
        "SELECT (SELECT id, name FROM dbo.json_rows ORDER BY id FOR JSON PATH, INCLUDE_NULL_VALUES) AS document",
    );
    let SqlValue::String(text) = &outcome.result_sets[0].rows[0][0] else {
        panic!("expected JSON text");
    };
    let parsed: serde_json::Value = serde_json::from_str(text).expect("valid JSON");
    assert_eq!(parsed[1]["name"], serde_json::Value::Null);
}

#[test]
fn a_time_converts_to_datetime_at_the_epoch() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for sql in [
        "SELECT CAST('01:00' AS datetime)",
        "SELECT CAST(CAST('01:00' AS time) AS datetime)",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
        assert_eq!(
            outcome.result_sets[0].rows[0][0],
            SqlValue::DateTime(
                chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(1, 0, 0)
                    .unwrap()
            ),
            "{sql}"
        );
    }
}

#[test]
fn update_from_accepts_an_implicit_target_and_a_cte() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.targets (id int NOT NULL PRIMARY KEY, name varchar(10) NOT NULL) \
         INSERT INTO dbo.targets (id, name) VALUES (1, 'a'), (2, 'b')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The target is not repeated in FROM; it is implicit.
    let outcome = engine.execute(
        &mut session,
        "UPDATE dbo.targets SET name = src.name \
         FROM (VALUES (1, 'x')) AS src(id, name) \
         WHERE dbo.targets.id = src.id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // `WITH … UPDATE` names the CTE in FROM.
    let outcome = engine.execute(
        &mut session,
        ";WITH picked AS (SELECT 2 AS id) \
         UPDATE t SET name = 'y' FROM dbo.targets AS t INNER JOIN picked ON picked.id = t.id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT name FROM dbo.targets ORDER BY id");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::String("x".to_owned())],
            vec![SqlValue::String("y".to_owned())],
        ]
    );
}

#[test]
fn dm_exec_sessions_lists_live_connections() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let _live = noelle_engine::activity::SessionGuard::new(
        u64::MAX - 9,
        9,
        noelle_engine::catalog::metadata::database_id("demo"),
        "APP_MIGRATIONS",
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT program_name, is_user_process, status FROM sys.dm_exec_sessions WHERE session_id = 9",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("APP_MIGRATIONS".to_owned()),
            SqlValue::Bit(true),
            SqlValue::String("sleeping".to_owned()),
        ]]
    );

    // `@@SPID` is this session, not a constant.
    let outcome = engine.execute(&mut session, "SELECT @@SPID");
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::Int(i32::try_from(session.id).unwrap_or(i32::MAX))
    );
}

#[test]
fn datetime_conversion_rejects_out_of_range_years() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CONVERT(datetime, '0260-02-01T03:06:28.000Z')",
    );
    assert_eq!(
        outcome.error.as_ref().map(|error| error.number),
        Some(242),
        "{:?}",
        outcome.error
    );

    // `smalldatetime` starts later than `datetime`.
    let outcome = engine.execute(&mut session, "SELECT CONVERT(smalldatetime, '1899-12-31')");
    assert_eq!(outcome.error.map(|error| error.number), Some(242));

    // A `datetime2` keeps the year because its range starts at 0001.
    let outcome = engine.execute(&mut session, "SELECT CAST('0260-02-01' AS datetime2)");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}

#[test]
fn convert_without_a_character_length_defaults_to_thirty() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    // A table column defaults to one character; CAST/CONVERT default to 30.
    let outcome = engine.execute(
        &mut session,
        "SELECT CAST(2034567890 AS VARCHAR) AS cast_value, CONVERT(VARCHAR, 2034567890) AS convert_value",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("2034567890".to_owned()),
            SqlValue::String("2034567890".to_owned()),
        ]]
    );
}

#[test]
fn iso8601_style_omits_a_zero_fraction() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CONVERT(varchar(19), CAST('2025-01-05T07:00:00' AS datetime), 126) AS whole, \
         CONVERT(varchar(30), CAST('2025-01-05T07:00:00.123' AS datetime), 126) AS fraction",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("2025-01-05T07:00:00".to_owned()),
            SqlValue::String("2025-01-05T07:00:00.123".to_owned()),
        ]]
    );
}

#[test]
fn drop_index_removes_it_from_the_metadata() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.indexed (value int NOT NULL) \
         CREATE INDEX ix_indexed ON dbo.indexed (value)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.indexes \
         WHERE name = 'ix_indexed' AND object_id = OBJECT_ID('dbo.indexed')",
    );
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(1)]]);

    let outcome = engine.execute(&mut session, "DROP INDEX ix_indexed ON dbo.indexed");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.indexes \
         WHERE name = 'ix_indexed' AND object_id = OBJECT_ID('dbo.indexed')",
    );
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(0)]]);
}

#[test]
fn slashed_and_dotted_iso_dates_convert() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for literal in ["1900/01/01", "1900.01.01", "1900/01/01 12:30:00"] {
        let outcome = engine.execute(
            &mut session,
            &format!("SELECT CONVERT(VARCHAR(19), CONVERT(DATETIME, '{literal}'), 126)"),
        );
        assert!(outcome.error.is_none(), "{literal}: {:?}", outcome.error);
        let value = &outcome.result_sets[0].rows[0][0];
        assert!(
            value.to_display_string().starts_with("1900-01-01T"),
            "{literal}: {value:?}"
        );
    }
}

#[test]
fn a_numeric_converts_to_bit() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CAST(CAST(0 AS decimal(1,0)) AS bit), CAST(CAST(2 AS decimal(1,0)) AS bit)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Bit(false), SqlValue::Bit(true)]]
    );
}

#[test]
fn an_after_delete_trigger_may_clear_the_children() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    // `CREATE TRIGGER` must be the only statement in its batch.
    for sql in [
        "CREATE TABLE dbo.parent (id int NOT NULL PRIMARY KEY)",
        "CREATE TABLE dbo.child (parent_id int NOT NULL, CONSTRAINT fk_child_parent \
           FOREIGN KEY (parent_id) REFERENCES dbo.parent (id))",
        "CREATE TRIGGER td_parent ON dbo.parent AFTER DELETE AS \
           DELETE FROM dbo.child WHERE parent_id IN (SELECT id FROM deleted)",
        "INSERT INTO dbo.parent (id) VALUES (1)",
        "INSERT INTO dbo.child (parent_id) VALUES (1)",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }

    let outcome = engine.execute(&mut session, "DELETE FROM dbo.parent WHERE id = 1");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM dbo.child");
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(0)]]);
}

#[test]
fn a_bounded_char_convert_truncates_the_style() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CONVERT(CHAR(5), CAST('1900-01-01 17:00:00' AS datetime), 114) AS time_text, \
         CONVERT(DATETIME, '1900-01-01 ' + CONVERT(CHAR(5), CAST('1900-01-01 17:00:00' AS datetime), 114), 20) AS combined",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("17:00".to_owned()),
            SqlValue::DateTime(
                chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(17, 0, 0)
                    .unwrap()
            ),
        ]]
    );
}

#[test]
fn restored_databases_do_not_share_key_positions_after_diverging() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for sql in [
        "CREATE TABLE ids (id int PRIMARY KEY)",
        "INSERT INTO ids VALUES (1)",
        "BACKUP DATABASE demo TO DISK = N'ids.bak' WITH COPY_ONLY, INIT",
        "RESTORE DATABASE branch FROM DISK = N'ids.bak' WITH REPLACE",
        "UPDATE ids SET id=2 WHERE id=1",
    ] {
        let result = engine.execute(&mut session, sql);
        assert!(result.error.is_none(), "{sql}: {:?}", result.error);
    }
    for (database, key) in [("demo", 2), ("branch", 1)] {
        session.database = database.into();
        let result = engine.execute(&mut session, &format!("INSERT INTO ids VALUES ({key})"));
        assert_eq!(result.error.map(|e| e.number), Some(2627), "{database}");
    }
}

#[test]
fn backup_and_restore_clone_a_database() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.backed (id int NOT NULL) INSERT INTO dbo.backed (id) VALUES (7)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "BACKUP DATABASE demo TO DISK = N'/var/opt/mssql/data/clone.bak' WITH COPY_ONLY, INIT",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "RESTORE DATABASE demo_clone FROM DISK = N'/var/opt/mssql/data/clone.bak' WITH REPLACE",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    session.database = "demo_clone".to_owned();
    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.backed");
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(7)]]);

    let outcome = engine.execute(
        &mut session,
        "ALTER DATABASE demo_clone SET SINGLE_USER WITH ROLLBACK IMMEDIATE",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "DROP DATABASE demo_clone");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
}

#[test]
fn serverproperty_reports_paths_and_the_edition() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CAST(SERVERPROPERTY('InstanceDefaultDataPath') AS nvarchar(400)) AS path, \
         CAST(SERVERPROPERTY('EngineEdition') AS nvarchar(10)) AS edition",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("/var/opt/mssql/data/".to_owned()),
            SqlValue::String("3".to_owned()),
        ]]
    );
}

#[test]
fn string_agg_joins_values_and_character_concatenation_is_text() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT STRING_AGG(name, ',') AS joined FROM (VALUES ('a'), ('b'), ('c')) AS v(name)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("a,b,c".to_owned())]]
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT CAST('A' AS char(1)) + CAST('B' AS char(1)) AS concatenated",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(
        matches!(
            outcome.result_sets[0].columns[0].data_type,
            SqlType::VarChar { .. } | SqlType::NVarChar { .. }
        ),
        "{:?}",
        outcome.result_sets[0].columns[0].data_type
    );
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("AB".to_owned())]]
    );
}

#[test]
fn round_and_eomonth_follow_sql_server() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT ROUND(CAST(12.345 AS decimal(10,3)), 2) AS rounded, \
         ROUND(CAST(12.349 AS decimal(10,3)), 2, 1) AS truncated, \
         CONVERT(varchar(10), EOMONTH(CAST('2024-02-10' AS date)), 23) AS end_of_month, \
         CONVERT(varchar(10), EOMONTH(CAST('2024-01-31' AS date), 1), 23) AS next_month",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets[0].rows[0];
    // ROUND keeps the argument's decimal(10,3) scale (SQL Server 2022).
    assert_eq!(row[0].to_display_string(), "12.350");
    assert_eq!(row[1].to_display_string(), "12.340");
    assert_eq!(row[2], SqlValue::String("2024-02-29".to_owned()));
    assert_eq!(row[3], SqlValue::String("2024-02-29".to_owned()));
}

#[test]
fn update_can_qualify_the_assignment_with_the_target_alias() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.programming (id int NOT NULL PRIMARY KEY, position int NOT NULL) \
         INSERT INTO dbo.programming (id, position) VALUES (1, 7), (2, 8)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        ";WITH ordered AS (SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS row_num FROM dbo.programming) \
         UPDATE programming SET programming.position = ordered.row_num \
         FROM dbo.programming AS programming INNER JOIN ordered ON ordered.id = programming.id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "SELECT position FROM dbo.programming ORDER BY id",
    );
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]]
    );
}

#[test]
fn style_twelve_formats_dates_in_not_in_predicates() {
    let result = run(
        &Engine::new(),
        "
        CREATE TABLE days (d datetime);
        INSERT INTO days VALUES ('20251115'),('20260103');
        SELECT CONVERT(char(6),d,12) FROM days
        WHERE CONVERT(char(6),d,12) NOT IN (SELECT '251115');",
    );
    assert_eq!(result.rows, [vec![SqlValue::String("260103".into())]]);
}

#[test]
fn six_digit_yymmdd_dates_convert() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    for (literal, expected) in [
        ("251115", "2025-11-15T00:00:00"),
        ("991115", "1999-11-15T00:00:00"),
        ("251115 13:45", "2025-11-15T13:45:00"),
    ] {
        let outcome = engine.execute(
            &mut session,
            &format!("SELECT CONVERT(varchar(19), CONVERT(datetime, '{literal}'), 126)"),
        );
        assert!(outcome.error.is_none(), "{literal}: {:?}", outcome.error);
        assert_eq!(
            outcome.result_sets[0].rows[0][0],
            SqlValue::String(expected.to_owned()),
            "{literal}"
        );
    }
}

#[test]
fn a_window_over_an_apply_sees_its_own_source() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.stages (id int NOT NULL, hhmm char(4) NOT NULL, seq int NOT NULL) \
         INSERT INTO dbo.stages (id, hhmm, seq) VALUES (1, '0800', 1), (1, '0900', 2)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT x.arrival FROM (VALUES (1)) AS v(id) OUTER APPLY ( \
           SELECT TOP 1 DATEADD(DAY, \
             SUM(CASE WHEN s.hhmm < p.hhmm THEN 1 ELSE 0 END) OVER (ORDER BY s.seq), \
             CAST('2024-01-01' AS date)) AS arrival \
           FROM dbo.stages AS s OUTER APPLY ( \
             SELECT TOP 1 p.hhmm FROM dbo.stages AS p \
             WHERE p.id = s.id AND p.seq = s.seq - 1) AS p \
           WHERE s.id = v.id ORDER BY s.seq DESC) AS x",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::DateTime(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
        )]]
    );
}

#[test]
fn window_value_functions_and_identity_projections_work() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.sequence_rows (id int NOT NULL PRIMARY KEY, value int NOT NULL) \
         INSERT INTO dbo.sequence_rows (id, value) VALUES (1, 10), (2, 20), (3, 30)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT id, LEAD(value) OVER (ORDER BY id) AS next_value, \
         LAG(value) OVER (ORDER BY id) AS previous_value, \
         CONCAT_WS('-', 'a', NULL, 'b') AS joined \
         FROM dbo.sequence_rows ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![
                SqlValue::Int(1),
                SqlValue::Int(20),
                SqlValue::Null,
                SqlValue::String("a-b".to_owned()),
            ],
            vec![
                SqlValue::Int(2),
                SqlValue::Int(30),
                SqlValue::Int(10),
                SqlValue::String("a-b".to_owned()),
            ],
            vec![
                SqlValue::Int(3),
                SqlValue::Null,
                SqlValue::Int(20),
                SqlValue::String("a-b".to_owned()),
            ],
        ]
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT IDENTITY(INT, 1, 1) AS leg_id, id INTO #leg FROM dbo.sequence_rows ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT leg_id FROM #leg ORDER BY leg_id");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1)],
            vec![SqlValue::Int(2)],
            vec![SqlValue::Int(3)],
        ]
    );
}

#[test]
fn clustered_unique_indexes_and_all_objects_are_supported() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.indexed_rows (id int NOT NULL) \
         CREATE UNIQUE CLUSTERED INDEX ux_indexed_rows ON dbo.indexed_rows (id)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.all_objects WHERE name = 'indexed_rows'",
    );
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(1)]]);
}

#[test]
fn compound_assignment_and_dbcc_with_no_infomsgs() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.identity_rows (id int IDENTITY(1,1) NOT NULL PRIMARY KEY) \
         INSERT INTO dbo.identity_rows DEFAULT VALUES",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "DECLARE @name SYSNAME = 'identity_rows'; DBCC CHECKIDENT (@name) WITH NO_INFOMSGS; \
         DECLARE @n INT = 0; SET @n += 2; SELECT @n AS value",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0].to_display_string(), "2");
}

#[test]
fn identity_generation_skips_explicit_values_and_scope_identity_reports_it() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.identity_values (id int IDENTITY(1,1) NOT NULL PRIMARY KEY, name varchar(10) NOT NULL) \
         SET IDENTITY_INSERT dbo.identity_values ON \
         INSERT INTO dbo.identity_values (id, name) VALUES (10, 'explicit') \
         SET IDENTITY_INSERT dbo.identity_values OFF \
         INSERT INTO dbo.identity_values (name) VALUES ('next')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "SELECT id, SCOPE_IDENTITY() AS generated FROM dbo.identity_values ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(10), SqlValue::Decimal(11.into())],
            vec![SqlValue::Int(11), SqlValue::Decimal(11.into())],
        ]
    );
}

#[test]
fn char_values_are_space_padded_like_sql_server() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.padded (code char(5) NOT NULL, name varchar(5) NOT NULL) \
         INSERT INTO dbo.padded (code, name) VALUES ('AB', 'CD')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT code, name FROM dbo.padded");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("AB   ".to_owned()),
            SqlValue::String("CD".to_owned()),
        ]]
    );
    let outcome = engine.execute(&mut session, "SELECT CAST('x' AS char(3)) AS padded");
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("x  ".to_owned())]]
    );
}

#[test]
fn trim_and_square_are_supported() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT TRIM('  ab  ') AS trimmed, SQUARE(3) AS squared",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("ab".to_owned()),
            SqlValue::Float(9.0),
        ]]
    );
}

#[test]
fn datetime_conversion_rounds_to_its_three_millisecond_grid() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CONVERT(CHAR(10), CAST('2026-10-13 23:59:59.999' AS datetime), 23) AS rounded, \
         CONVERT(CHAR(23), CAST('2026-10-13 23:59:59.997' AS datetime), 121) AS unchanged",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("2026-10-14".to_owned()),
            SqlValue::String("2026-10-13 23:59:59.997".to_owned()),
        ]]
    );
}

#[test]
fn try_cast_respects_the_session_date_format_for_year_first_literals() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT CONVERT(CHAR(10), TRY_CAST('2026-10-13 00:00:00.000' AS DATETIME), 23) AS day",
    );
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("2026-10-13".to_owned())]]
    );

    let outcome = engine.execute(
        &mut session,
        "SET DATEFORMAT MDY; SET LANGUAGE Brazilian; \
         SELECT CONVERT(CHAR(10), TRY_CAST('2026-10-13 00:00:00.000' AS DATETIME), 23) AS day, \
                CONVERT(CHAR(10), TRY_CAST('2026-10-13T00:00:00.000' AS DATETIME), 23) AS iso",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::Null,
            SqlValue::String("2026-10-13".to_owned()),
        ]]
    );
}

#[test]
fn dateadd_overflow_is_error_517() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT DATEADD(DAY, 1, CAST('9999-12-31' AS datetime))",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(517));
}

#[test]
fn negative_integer_literals_keep_their_integer_type() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(&mut session, "SELECT -1 AS value");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let set = &outcome.result_sets[0];
    assert_eq!(set.columns[0].data_type, SqlType::Int);
    assert_eq!(set.rows[0][0], SqlValue::Int(-1));
}

#[test]
fn a_union_orders_by_the_first_branchs_qualified_columns() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE b (id int, nome varchar(10));
         INSERT INTO b VALUES (1, 'z'), (2, 'a');
         SELECT b.nome, b.id FROM b WHERE b.id = 1
         UNION ALL
         SELECT b.nome, b.id FROM b WHERE b.id = 2
         ORDER BY b.nome",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets.last().unwrap().rows;
    assert_eq!(rows[0][0], SqlValue::String("a".to_owned()));
    assert_eq!(rows[1][0], SqlValue::String("z".to_owned()));
}

#[test]
fn equality_seeks_return_the_same_rows_as_a_scan() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let mut setup = String::from(
        "CREATE TABLE parent (id int PRIMARY KEY, code varchar(10));
         CREATE TABLE child (id int PRIMARY KEY, parent_id int NULL, name varchar(10));",
    );
    for id in 1..=40 {
        setup.push_str(&format!(
            "INSERT INTO parent VALUES ({id}, 'Code{id}'); INSERT INTO child VALUES ({id}, {}, 'c{id}');",
            if id % 5 == 0 { "NULL".to_owned() } else { (id % 7).to_string() }
        ));
    }
    let outcome = engine.execute(&mut session, &setup);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let scalar = |session: &mut Session, sql: &str| {
        let outcome = engine.execute(session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
        outcome.result_sets.last().unwrap().rows[0][0].clone()
    };
    // Each query seeks; its pair cannot (`+ 0` hides the column) and scans.
    for (seek, scan) in [
        (
            "SELECT SUM(n) FROM (SELECT (SELECT COUNT(*) FROM child WHERE child.parent_id = parent.id) AS n FROM parent) t",
            "SELECT SUM(n) FROM (SELECT (SELECT COUNT(*) FROM child WHERE child.parent_id + 0 = parent.id) AS n FROM parent) t",
        ),
        (
            "DECLARE @p int = 3; SELECT COUNT(*) FROM child WHERE parent_id = @p",
            "DECLARE @p int = 3; SELECT COUNT(*) FROM child WHERE parent_id + 0 = @p",
        ),
        (
            "DECLARE @p int; SELECT COUNT(*) FROM child WHERE parent_id = @p",
            "DECLARE @p int; SELECT COUNT(*) FROM child WHERE parent_id + 0 = @p",
        ),
        (
            "SELECT COUNT(*) FROM parent WHERE code = 'CODE7'",
            "SELECT COUNT(*) FROM parent WHERE code + '' = 'CODE7'",
        ),
        (
            "SELECT COUNT(*) FROM parent p LEFT JOIN child c ON c.id = p.id WHERE c.parent_id = 2",
            "SELECT COUNT(*) FROM parent p LEFT JOIN child c ON c.id = p.id WHERE c.parent_id + 0 = 2",
        ),
    ] {
        let sought = scalar(&mut session, seek);
        assert_eq!(sought, scalar(&mut session, scan), "{seek}");
        // Only the NULL key selects nothing.
        if !seek.contains("@p int;") {
            assert_ne!(sought, SqlValue::Int(0), "{seek} selects rows");
        }
    }
}

#[test]
fn a_false_conjunct_guards_the_next_one() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE g (id numeric(18), v int);
         INSERT INTO g VALUES (1, 0), (9100000005, 0);
         DECLARE @J0 numeric(18) = 9100000000;
         UPDATE g SET v = CAST(id - @J0 AS int) WHERE id BETWEEN @J0 AND @J0 + 10 AND CAST(id - @J0 AS int) % 5 = 0;
         SELECT SUM(v) FROM g WHERE id >= @J0 AND CAST(id - @J0 AS int) > 0",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets.last().unwrap().rows[0][0],
        SqlValue::Int(5)
    );
}

#[test]
fn index_probed_joins_return_the_same_rows_as_a_scan() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let mut setup = String::from(
        "CREATE TABLE line (id int PRIMARY KEY, kind varchar(5));
         CREATE TABLE trip (id int PRIMARY KEY, line_id int NULL);",
    );
    for id in 1..=100 {
        setup.push_str(&format!(
            "INSERT INTO line VALUES ({id}, '{}');",
            if id % 2 == 0 { "M" } else { "U" }
        ));
    }
    for id in 1..=12 {
        setup.push_str(&format!(
            "INSERT INTO trip VALUES ({id}, {});",
            if id % 4 == 0 {
                "NULL".to_owned()
            } else {
                (id * 9 % 130).to_string()
            }
        ));
    }
    let outcome = engine.execute(&mut session, &setup);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = |session: &mut Session, sql: &str| {
        let outcome = engine.execute(session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
        outcome.result_sets.last().unwrap().rows.clone()
    };
    for (probe, scan) in [
        (
            "SELECT t.id, l.id, l.kind FROM trip t LEFT JOIN line l ON l.id = t.line_id ORDER BY t.id",
            "SELECT t.id, l.id, l.kind FROM trip t LEFT JOIN line l ON l.id + 0 = t.line_id ORDER BY t.id",
        ),
        (
            "SELECT t.id, l.kind FROM trip t JOIN line l ON t.line_id = l.id AND l.kind = 'M' ORDER BY t.id",
            "SELECT t.id, l.kind FROM trip t JOIN line l ON t.line_id = l.id + 0 AND l.kind = 'M' ORDER BY t.id",
        ),
    ] {
        let probed = rows(&mut session, probe);
        assert!(!probed.is_empty(), "{probe}");
        assert_eq!(probed, rows(&mut session, scan), "{probe}");
    }
}

#[test]
fn a_seek_converts_its_value_to_the_column_type() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let mut setup =
        String::from("CREATE TABLE member (id numeric(9) PRIMARY KEY, name varchar(10));");
    for id in 1..=40 {
        setup.push_str(&format!("INSERT INTO member VALUES ({id}, 'm{id}');"));
    }
    let outcome = engine.execute(&mut session, &setup);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "DECLARE @m varchar(10) = '7'; SELECT name FROM member WHERE id = @m",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets.last().unwrap().rows,
        vec![vec![SqlValue::String("m7".to_owned())]]
    );
}

#[test]
fn two_uncorrelated_subqueries_in_one_row_keep_their_own_results() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE a (v int); CREATE TABLE b (v int); CREATE TABLE target (x int, y int, z int);
         INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (30), (40);
         INSERT INTO target SELECT n, (SELECT MIN(v) FROM a), (SELECT MIN(v) FROM b)
         FROM (VALUES (1), (2), (3)) t(n);
         SELECT SUM(y), SUM(z) FROM target",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets.last().unwrap().rows[0],
        vec![SqlValue::Int(3), SqlValue::Int(90)]
    );
}

#[test]
fn correlated_exists_on_equalities_matches_per_row_semantics() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    for sql in [
        "CREATE TABLE o (id int, a int, b varchar(10))",
        "INSERT INTO o VALUES (1, 1, 'x'), (2, 2, 'Y '), (3, NULL, 'x'), (4, 4, 'z'), (5, 5, 'x')",
        "CREATE TABLE i (a numeric(18), b varchar(10), flag char(1))",
        "INSERT INTO i VALUES (1, 'X', 'S'), (2, 'y', 'S'), (NULL, 'x', 'S'), (4, 'z', 'N'), (5, 'x', 'S'), (5, 'x', 'S')",
        "CREATE TABLE c (code varchar(10))",
        "INSERT INTO c VALUES ('01'), ('4')",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }
    let ids = |sql: &str, session: &mut Session| -> Vec<SqlValue> {
        let outcome = engine.execute(session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
        outcome.result_sets[0]
            .rows
            .iter()
            .map(|row| row[0].clone())
            .collect()
    };
    assert_eq!(
        ids(
            "SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.a = o.a AND i.b = o.b AND i.flag = 'S') ORDER BY id",
            &mut session
        ),
        vec![SqlValue::Int(1), SqlValue::Int(2), SqlValue::Int(5)]
    );
    assert_eq!(
        ids(
            "SELECT id FROM o WHERE NOT EXISTS (SELECT 1 FROM i WHERE i.a = o.a AND i.flag = 'S') ORDER BY id",
            &mut session
        ),
        vec![SqlValue::Int(3), SqlValue::Int(4)]
    );
    // A string compared with a number converts: '01' = 1.
    assert_eq!(
        ids(
            "SELECT id FROM o WHERE EXISTS (SELECT 1 FROM c WHERE c.code = o.a) ORDER BY id",
            &mut session
        ),
        vec![SqlValue::Int(1), SqlValue::Int(4)]
    );
}

#[test]
fn cross_join_filters_each_side_before_joining() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "DECLARE @tally TABLE (n INT PRIMARY KEY);
         DECLARE @i INT = 1;
         WHILE @i <= 50 BEGIN INSERT INTO @tally (n) VALUES (@i); SET @i = @i + 1; END;
         DECLARE @limit INT = 3;
         SELECT s.n, v.n FROM @tally s CROSS JOIN @tally v
         WHERE s.n <= @limit AND v.n <= 2 AND s.n <> v.n ORDER BY s.n, v.n;
         SELECT COUNT(*) FROM @tally s, @tally v CROSS JOIN @tally w
         WHERE s.n = v.n AND w.n <= 2 AND s.n <= 5;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let pairs: Vec<(i64, i64)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::Int(s), SqlValue::Int(v)) => (i64::from(*s), i64::from(*v)),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(pairs, vec![(1, 2), (2, 1), (3, 1), (3, 2)]);
    assert_eq!(outcome.result_sets[1].rows, vec![vec![SqlValue::Int(10)]]);
}

#[test]
fn top_on_unfiltered_cross_join_with_row_number_tally_returns_exact_count() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT TOP (5) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n
         FROM sys.all_columns a CROSS JOIN sys.all_columns b",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::BigInt(1)],
            vec![SqlValue::BigInt(2)],
            vec![SqlValue::BigInt(3)],
            vec![SqlValue::BigInt(4)],
            vec![SqlValue::BigInt(5)],
        ]
    );
}
