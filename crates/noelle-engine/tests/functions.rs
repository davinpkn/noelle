//! Built-in scalar functions the application's procedures use.

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn values(sql: &str) -> Vec<SqlValue> {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(&mut session, sql);
    assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    outcome.result_sets.last().expect("a result set").rows[0].clone()
}

fn error_number(sql: &str) -> Option<u32> {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    engine
        .execute(&mut session, sql)
        .error
        .map(|error| error.number)
}

#[test]
fn floor_ceiling_and_sign_keep_the_argument_type() {
    assert_eq!(
        values(
            "SELECT FLOOR(7), CEILING(-7), SIGN(-3), SIGN(0), FLOOR(CAST(2.7 AS float)), CEILING(CAST(2.1 AS float))"
        ),
        vec![
            SqlValue::Int(7),
            SqlValue::Int(-7),
            SqlValue::Int(-1),
            SqlValue::Int(0),
            SqlValue::Float(2.0),
            SqlValue::Float(3.0),
        ]
    );
    let row =
        values("SELECT FLOOR(CAST(2.75 AS decimal(5, 2))), CEILING(CAST(2.25 AS decimal(5, 2)))");
    assert_eq!(row[0].to_display_string(), "2");
    assert_eq!(row[1].to_display_string(), "3");
}

#[test]
fn power_pi_and_trigonometry() {
    assert_eq!(
        values("SELECT POWER(2, 10), ACOS(1E0), COS(0E0), ROUND(PI(), 4)")[..3],
        [
            SqlValue::Int(1024),
            SqlValue::Float(0.0),
            SqlValue::Float(1.0)
        ]
    );
    assert_eq!(error_number("SELECT ACOS(2E0)"), Some(3623));
    assert_eq!(error_number("SELECT LOG(0E0)"), Some(3623));
    assert_eq!(
        values("SELECT LOG(100E0, 10E0)"),
        vec![SqlValue::Float(2.0)]
    );
}

#[test]
fn date_from_parts_and_isdate() {
    assert_eq!(
        values(
            "SELECT CONVERT(varchar(10), DATEFROMPARTS(2026, 2, 28), 120), ISDATE('2026-02-30'), ISDATE('2026-02-28')"
        ),
        vec![
            SqlValue::String("2026-02-28".to_owned()),
            SqlValue::Int(0),
            SqlValue::Int(1),
        ]
    );
    assert_eq!(error_number("SELECT DATEFROMPARTS(2026, 13, 1)"), Some(289));
    assert_eq!(
        values("SELECT CONVERT(varchar(19), DATETIMEFROMPARTS(2026, 1, 2, 3, 4, 5, 0), 120)"),
        vec![SqlValue::String("2026-01-02 03:04:05".to_owned())]
    );
}

#[test]
fn session_context_round_trips() {
    assert_eq!(
        values(
            "EXEC sp_set_session_context @key = N'tenant', @value = N'HMG'; SELECT SESSION_CONTEXT(N'tenant')"
        ),
        vec![SqlValue::String("HMG".to_owned())]
    );
}

#[test]
fn catch_block_assignments_see_error_procedure() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE dbo.p_fails AS RAISERROR('boom', 16, 1)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "DECLARE @p nvarchar(128); BEGIN TRY EXEC dbo.p_fails END TRY BEGIN CATCH SET @p = ERROR_PROCEDURE() END CATCH; SELECT @p",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets.last().unwrap().rows[0][0],
        SqlValue::String("p_fails".to_owned())
    );
}

#[test]
fn reseeding_an_unused_identity_makes_the_value_itself_next() {
    // Each value was checked against SQL Server 2022.
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE a (id int IDENTITY(1,1), v int);
         CREATE TABLE b (id int IDENTITY(1,1), v int);
         CREATE TABLE c (id int IDENTITY(1,1), v int);
         SELECT IDENT_CURRENT('a');
         DBCC CHECKIDENT('a', RESEED, 0); INSERT a(v) VALUES (1); SELECT MAX(id) FROM a;
         INSERT b(v) VALUES (1); DELETE b; DBCC CHECKIDENT('b', RESEED, 0);
         INSERT b(v) VALUES (1); SELECT MAX(id) FROM b;
         INSERT c(v) VALUES (1); TRUNCATE TABLE c; DBCC CHECKIDENT('c', RESEED, 5);
         INSERT c(v) VALUES (1); SELECT MAX(id) FROM c;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let firsts: Vec<String> = outcome
        .result_sets
        .iter()
        .filter(|set| !set.rows.is_empty())
        .map(|set| set.rows[0][0].to_display_string())
        .collect();
    assert_eq!(firsts, ["1", "0", "1", "5"]);
}

#[test]
fn a_styled_convert_in_a_declaration_fits_its_length() {
    assert_eq!(
        values(
            "DECLARE @d date = '2041-01-15'; DECLARE @x date = CONVERT(varchar(7), @d, 120) + '-01'; SELECT CONVERT(varchar(10), @x, 120)"
        ),
        vec![SqlValue::String("2041-01-01".to_owned())]
    );
}

#[test]
fn numeric_results_follow_sql_servers_precision_and_scale() {
    // Values and types checked against SQL Server 2022.
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT 2.0/3 a, 5.0/7*100 b, CAST(10 AS decimal(38,10))/3 c, 1.5 + 2.25 d, 1/3.0 e, 7 * 1.25 f, 7 / 2 g, 7 % 3 h",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    let rendered: Vec<String> = result.rows[0]
        .iter()
        .map(SqlValue::to_display_string)
        .collect();
    assert_eq!(
        rendered,
        [
            "0.666666",
            "71.428500",
            "3.3333333333",
            "3.75",
            "0.333333",
            "8.75",
            "3",
            "1"
        ]
    );
    let types: Vec<String> = result
        .columns
        .iter()
        .map(|column| format!("{:?}", column.data_type))
        .collect();
    assert_eq!(types[0], "Decimal { precision: 7, scale: 6 }");
    assert_eq!(types[1], "Decimal { precision: 11, scale: 6 }");
    assert_eq!(types[2], "Decimal { precision: 38, scale: 10 }");
    assert_eq!(types[3], "Decimal { precision: 4, scale: 2 }");
    assert_eq!(types[6], "Int");
    let outcome = engine.execute(&mut session, "SELECT 2147483647 + 1");
    assert_eq!(outcome.error.map(|error| error.number), Some(8115));
}

#[test]
fn nullif_takes_its_first_arguments_type() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "SELECT NULLIF(COUNT(*), 0) AS n, 10 / NULLIF(COUNT(*), 0) AS q FROM (SELECT 1 AS x UNION ALL SELECT 2) t",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    assert_eq!(result.rows[0], vec![SqlValue::Int(2), SqlValue::Int(5)]);
    assert_eq!(format!("{:?}", result.columns[1].data_type), "Int");
}

#[test]
fn datalength_counts_storage_bytes() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE f (img image NULL, n nvarchar(10), v varchar(10));
         INSERT INTO f VALUES (CONVERT(image, 0x0102030405), N'abc', 'abc');
         SELECT DATALENGTH(img), DATALENGTH(n), DATALENGTH(v), DATALENGTH('abc'), DATALENGTH(1), DATALENGTH(CAST(1 AS bigint)) FROM f",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets.last().unwrap().rows[0];
    let lengths: Vec<String> = row.iter().map(SqlValue::to_display_string).collect();
    assert_eq!(lengths, ["5", "6", "3", "3", "4", "8"]);
}

#[test]
fn checkident_without_a_value_catches_up_with_the_column() {
    // Checked against SQL Server 2022: the next id is 11.
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE ci (id int IDENTITY(1,1), v int);
         SET IDENTITY_INSERT ci ON; INSERT ci(id, v) VALUES (10, 1); SET IDENTITY_INSERT ci OFF;
         DBCC CHECKIDENT('ci', RESEED, 1);
         DBCC CHECKIDENT('ci');
         INSERT ci(v) VALUES (2);
         SELECT MAX(id) FROM ci",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets.last().unwrap().rows[0][0],
        SqlValue::Int(11)
    );
}

#[test]
fn round_keeps_the_type_and_takes_negative_lengths() {
    // Checked against SQL Server 2022.
    assert_eq!(
        values(
            "SELECT ROUND(90, 0, 1), ROUND(95, -1), ROUND(95, -1, 1), ROUND(CAST(90.7 AS decimal(5,1)), 0, 1)"
        ),
        vec![
            SqlValue::Int(90),
            SqlValue::Int(100),
            SqlValue::Int(90),
            SqlValue::Decimal(rust_decimal::Decimal::new(900, 1)),
        ]
    );
    assert_eq!(
        values("SELECT CONVERT(varchar(19), CAST('2031-01-01T10:00' AS datetime), 120)"),
        vec![SqlValue::String("2031-01-01 10:00:00".to_owned())]
    );
}

#[test]
fn string_agg_within_group_orders_the_values() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE sa (grp int, seq numeric(2), tok varchar(10));
         INSERT INTO sa VALUES (1, 2, 'FA'), (1, 1, 'P544D'), (1, 3, 'TD'), (2, 1, 'X');
         SELECT grp, STRING_AGG(tok, '/') WITHIN GROUP (ORDER BY seq) FROM sa GROUP BY grp ORDER BY grp;
         SELECT STRING_AGG(tok, ',') WITHIN GROUP (ORDER BY seq DESC, tok) FROM sa;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::String("P544D/FA/TD".to_owned())],
            vec![SqlValue::Int(2), SqlValue::String("X".to_owned())],
        ]
    );
    assert_eq!(
        outcome.result_sets[1].rows,
        vec![vec![SqlValue::String("TD,FA,P544D,X".to_owned())]]
    );
}
