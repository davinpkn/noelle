//! Integration tests for `FORMAT()`, `UNPIVOT`, and `ROWS`/`RANGE` window frames.

use noelle_engine::{Engine, Session};
use noelle_types::{ResultSet, SqlType, SqlValue};

fn run(engine: &Engine, sql: &str) -> ResultSet {
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(&mut session, sql);
    assert!(
        outcome.error.is_none(),
        "unexpected error for `{sql}`: {:?}",
        outcome.error
    );
    outcome
        .result_sets
        .into_iter()
        .last()
        .expect("query produced a result set")
}

fn scalar(engine: &Engine, sql: &str) -> SqlValue {
    let rs = run(engine, sql);
    assert_eq!(rs.rows.len(), 1, "expected 1 row for `{sql}`");
    rs.rows[0][0].clone()
}

// ============================================================================
// FORMAT(value, format [, culture])
// ============================================================================

#[test]
fn format_null_propagation_and_return_type() {
    let engine = Engine::new();
    let rs = run(&engine, "SELECT FORMAT(1234, 'N2') AS formatted");
    assert!(
        matches!(rs.columns[0].data_type, SqlType::NVarChar { .. }),
        "expected nvarchar, got {:?}",
        rs.columns[0].data_type
    );
    assert_eq!(rs.rows[0][0], SqlValue::String("1,234.00".to_owned()));

    assert_eq!(scalar(&engine, "SELECT FORMAT(NULL, 'N2')"), SqlValue::Null);
    assert_eq!(scalar(&engine, "SELECT FORMAT(1234, NULL)"), SqlValue::Null);
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234, 'N2', NULL)"),
        SqlValue::String("1,234.00".to_owned())
    );
}

#[test]
fn format_datetime_tokens_and_standard_patterns() {
    let engine = Engine::new();
    let dt = "CAST('2024-03-05 14:07:09.123' AS DATETIME2)";

    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT FORMAT({dt}, 'yyyy-MM-dd HH:mm:ss.fff')")
        ),
        SqlValue::String("2024-03-05 14:07:09.123".to_owned())
    );
    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT FORMAT({dt}, 'yy/M/d h:m:s tt H hh')")
        ),
        SqlValue::String("24/3/5 2:7:9 PM 14 02".to_owned())
    );
    assert_eq!(
        scalar(
            &engine,
            &format!("SELECT FORMAT({dt}, 'dddd, ddd MMMM MMM')")
        ),
        SqlValue::String("Tuesday, Tue March Mar".to_owned())
    );

    // Standard date/time patterns across cultures
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'd', 'en-US')")),
        SqlValue::String("3/5/2024".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'd', 'pt-BR')")),
        SqlValue::String("05/03/2024".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'd', 'de-DE')")),
        SqlValue::String("05.03.2024".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'D', 'pt-BR')")),
        SqlValue::String("terça-feira, 5 de março de 2024".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'D', 'de-DE')")),
        SqlValue::String("Dienstag, 5. März 2024".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 't', 'en-US')")),
        SqlValue::String("2:07 PM".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'T', 'de-DE')")),
        SqlValue::String("14:07:09".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 's')")),
        SqlValue::String("2024-03-05T14:07:09".to_owned())
    );
    assert_eq!(
        scalar(&engine, &format!("SELECT FORMAT({dt}, 'o')")),
        SqlValue::String("2024-03-05T14:07:09.1230000".to_owned())
    );

    // DATE and TIME values
    assert_eq!(
        scalar(
            &engine,
            "SELECT FORMAT(CAST('2024-12-25' AS DATE), 'dd/MM/yyyy')"
        ),
        SqlValue::String("25/12/2024".to_owned())
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT FORMAT(CAST('09:05:03' AS TIME), 'HH:mm:ss')"
        ),
        SqlValue::String("09:05:03".to_owned())
    );
}

#[test]
fn format_numeric_standard_custom_and_cultures() {
    let engine = Engine::new();

    // Standard numeric formats in en-US
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234567.891, 'N')"),
        SqlValue::String("1,234,567.89".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234567.896, 'N2')"),
        SqlValue::String("1,234,567.90".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234567.896, 'F2')"),
        SqlValue::String("1234567.90".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234.5, 'C', 'en-US')"),
        SqlValue::String("$1,234.50".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234.5, 'C2', 'pt-BR')"),
        SqlValue::String("R$ 1.234,50".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234.5, 'C2', 'de-DE')"),
        SqlValue::String("1.234,50 €".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(0.1234, 'P')"),
        SqlValue::String("12.34%".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(0.1234, 'P1', 'pt-BR')"),
        SqlValue::String("12,3%".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(42, 'D5')"),
        SqlValue::String("00042".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(-42, 'D5')"),
        SqlValue::String("-00042".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(255, 'X')"),
        SqlValue::String("FF".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(255, 'x4')"),
        SqlValue::String("00ff".to_owned())
    );

    // Custom numeric patterns
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234.5, '#,##0.00', 'en-US')"),
        SqlValue::String("1,234.50".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1234.5, '#,##0.00', 'de-DE')"),
        SqlValue::String("1.234,50".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(7, '0000')"),
        SqlValue::String("0007".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1.5, '0.0#')"),
        SqlValue::String("1.5".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(1.56, '0.0#')"),
        SqlValue::String("1.56".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(0, '#,##0;(#,##0);Zero')"),
        SqlValue::String("Zero".to_owned())
    );
    assert_eq!(
        scalar(&engine, "SELECT FORMAT(-42, '#,##0;(#,##0);Zero')"),
        SqlValue::String("(42)".to_owned())
    );
}

#[test]
fn format_in_procedural_variable_and_error_cases() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "DECLARE @out nvarchar(50) = FORMAT(9876.5, 'N2', 'pt-BR'); SELECT @out;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("9.876,50".to_owned())]]
    );

    // Unsupported culture reports Msg 9818.
    let err = engine
        .execute(&mut session, "SELECT FORMAT(123, 'N2', 'xx-INVALID')")
        .error
        .expect("invalid culture should error");
    assert_eq!(err.number, 9818);

    // Invalid value type reports Msg 8116.
    let err = engine
        .execute(&mut session, "SELECT FORMAT('not-a-number', 'N2')")
        .error
        .expect("varchar argument should error");
    assert_eq!(err.number, 8116);

    // Percent scaling near Decimal::MAX must raise 8115, not panic the worker.
    let err = engine
        .execute(
            &mut session,
            "SELECT FORMAT(CAST(79228162514264337593543950335 AS decimal(38,0)), 'P')",
        )
        .error
        .expect("percent overflow should error");
    assert_eq!(err.number, 8115);

    // A finite float above rust_decimal's range is not "Infinity".
    let value = scalar(&engine, "SELECT FORMAT(CAST(1e300 AS float), 'G')");
    let SqlValue::String(text) = value else {
        panic!("FORMAT should return a string");
    };
    assert_eq!(text, "1E+300");
}

// ============================================================================
// UNPIVOT
// ============================================================================

#[test]
fn unpivot_basic_and_null_omission() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let setup = engine.execute(
        &mut session,
        "CREATE TABLE dbo.quarterly_sales (
             dept nvarchar(20) NOT NULL,
             q1 int NULL,
             q2 int NULL,
             q3 int NULL
         );
         INSERT INTO dbo.quarterly_sales VALUES
             ('Sales', 100, NULL, 300),
             ('Ops', NULL, 250, NULL),
             ('Empty', NULL, NULL, NULL);",
    );
    assert!(setup.error.is_none(), "{:?}", setup.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT u.dept, u.quarter, u.amount
         FROM dbo.quarterly_sales
         UNPIVOT (amount FOR quarter IN (q1, q2, q3)) AS u
         ORDER BY u.dept, u.quarter",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![
                SqlValue::String("Ops".to_owned()),
                SqlValue::String("q2".to_owned()),
                SqlValue::Int(250),
            ],
            vec![
                SqlValue::String("Sales".to_owned()),
                SqlValue::String("q1".to_owned()),
                SqlValue::Int(100),
            ],
            vec![
                SqlValue::String("Sales".to_owned()),
                SqlValue::String("q3".to_owned()),
                SqlValue::Int(300),
            ],
        ]
    );
}

#[test]
fn unpivot_derived_table_and_aggregation() {
    let engine = Engine::new();
    let rs = run(
        &engine,
        "SELECT metric, SUM(val) AS total
         FROM (
             SELECT 'a' AS grp, 10 AS m1, 20 AS m2
             UNION ALL
             SELECT 'b' AS grp, 30 AS m1, NULL AS m2
         ) AS src
         UNPIVOT (val FOR metric IN (m1, m2)) AS u
         GROUP BY metric
         ORDER BY metric",
    );
    assert_eq!(
        rs.rows,
        vec![
            vec![SqlValue::String("m1".to_owned()), SqlValue::Int(40)],
            vec![SqlValue::String("m2".to_owned()), SqlValue::Int(20)],
        ]
    );
}

#[test]
fn unpivot_rejects_mixed_types_and_duplicate_columns() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    // int and bigint cannot share the value column.
    let err = engine
        .execute(
            &mut session,
            "SELECT * FROM (SELECT CAST(1 AS int) a, CAST(2 AS bigint) b) t
             UNPIVOT (v FOR k IN (a, b)) u",
        )
        .error
        .expect("mixed UNPIVOT types should error");
    assert_eq!(err.number, 8167);

    let err = engine
        .execute(
            &mut session,
            "SELECT * FROM (SELECT CAST(1 AS int) a) t
             UNPIVOT (v FOR k IN (a, a)) u",
        )
        .error
        .expect("duplicate UNPIVOT column should error");
    assert_eq!(err.number, 8156);
}

#[test]
fn unpivot_unknown_column_reports_207() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.u_err (id int, a int);
         SELECT * FROM dbo.u_err UNPIVOT (v FOR k IN (a, missing_col)) AS u;",
    );
    let err = outcome.error.expect("missing column should error");
    assert_eq!(err.number, 207);
}

// ============================================================================
// ROWS / RANGE window frames
// ============================================================================

#[test]
fn window_rows_moving_average_and_running_total() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let setup = engine.execute(
        &mut session,
        "CREATE TABLE dbo.metrics (id int NOT NULL, val int NOT NULL);
         INSERT INTO dbo.metrics VALUES (1, 10), (2, 20), (3, 30), (4, 40), (5, 50);",
    );
    assert!(setup.error.is_none(), "{:?}", setup.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT
             id,
             SUM(val) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running_sum,
             SUM(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS moving_sum,
             AVG(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS moving_avg,
             COUNT(*) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) AS prev_count,
             SUM(val) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) AS prev_sum
         FROM dbo.metrics
         ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows.len(), 5);

    // Row 1 (val=10): running=10, moving=[10,20]=30, avg=15, prev_count=0, prev_sum=NULL
    assert_eq!(rows[0][1], SqlValue::Int(10));
    assert_eq!(rows[0][2], SqlValue::Int(30));
    assert_eq!(rows[0][3], SqlValue::Int(15));
    assert_eq!(rows[0][4], SqlValue::Int(0));
    assert_eq!(rows[0][5], SqlValue::Null);

    // Row 3 (val=30): running=60, moving=[20,30,40]=90, avg=30, prev_count=2, prev_sum=30
    assert_eq!(rows[2][1], SqlValue::Int(60));
    assert_eq!(rows[2][2], SqlValue::Int(90));
    assert_eq!(rows[2][3], SqlValue::Int(30));
    assert_eq!(rows[2][4], SqlValue::Int(2));
    assert_eq!(rows[2][5], SqlValue::Int(30));

    // Row 5 (val=50): running=150, moving=[40,50]=90, avg=45, prev_count=2, prev_sum=70
    assert_eq!(rows[4][1], SqlValue::Int(150));
    assert_eq!(rows[4][2], SqlValue::Int(90));
    assert_eq!(rows[4][3], SqlValue::Int(45));
    assert_eq!(rows[4][4], SqlValue::Int(2));
    assert_eq!(rows[4][5], SqlValue::Int(70));
}

#[test]
fn window_shorthand_single_bound_forms() {
    let engine = Engine::new();
    let rs = run(
        &engine,
        "SELECT
             id,
             SUM(val) OVER (ORDER BY id ROWS UNBOUNDED PRECEDING) AS up_to_now,
             SUM(val) OVER (ORDER BY id ROWS 1 PRECEDING) AS last_two,
             SUM(val) OVER (ORDER BY id ROWS CURRENT ROW) AS just_me
         FROM (VALUES (1, 10), (2, 20), (3, 30)) AS t(id, val)
         ORDER BY id",
    );
    assert_eq!(
        rs.rows,
        vec![
            vec![
                SqlValue::Int(1),
                SqlValue::Int(10),
                SqlValue::Int(10),
                SqlValue::Int(10),
            ],
            vec![
                SqlValue::Int(2),
                SqlValue::Int(30),
                SqlValue::Int(30),
                SqlValue::Int(20),
            ],
            vec![
                SqlValue::Int(3),
                SqlValue::Int(60),
                SqlValue::Int(50),
                SqlValue::Int(30),
            ],
        ]
    );
}

#[test]
fn window_range_includes_peer_rows() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let setup = engine.execute(
        &mut session,
        "CREATE TABLE dbo.ties (id int NOT NULL, grp int NOT NULL, val int NOT NULL);
         INSERT INTO dbo.ties VALUES
             (1, 10, 1),
             (2, 10, 2),
             (3, 20, 5),
             (4, 20, 7),
             (5, 30, 10);",
    );
    assert!(setup.error.is_none(), "{:?}", setup.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT
             id,
             SUM(val) OVER (ORDER BY grp RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS range_running,
             SUM(val) OVER (ORDER BY grp ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS rows_running,
             SUM(val) OVER (ORDER BY grp RANGE BETWEEN CURRENT ROW AND CURRENT ROW) AS peer_sum,
             SUM(val) OVER (ORDER BY grp RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS range_suffix
         FROM dbo.ties
         ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;

    // Peer group grp=10 has values 1 and 2 (sum=3): both rows see range_running=3, peer_sum=3, suffix=25
    assert_eq!(rows[0][1], SqlValue::Int(3));
    assert_eq!(rows[1][1], SqlValue::Int(3));
    assert_eq!(rows[0][3], SqlValue::Int(3));
    assert_eq!(rows[1][3], SqlValue::Int(3));
    assert_eq!(rows[0][4], SqlValue::Int(25));
    assert_eq!(rows[1][4], SqlValue::Int(25));

    // Peer group grp=20 has values 5 and 7 (sum=12): both rows see range_running=15, peer_sum=12, suffix=22
    assert_eq!(rows[2][1], SqlValue::Int(15));
    assert_eq!(rows[3][1], SqlValue::Int(15));
    assert_eq!(rows[2][3], SqlValue::Int(12));
    assert_eq!(rows[3][3], SqlValue::Int(12));
    assert_eq!(rows[2][4], SqlValue::Int(22));
    assert_eq!(rows[3][4], SqlValue::Int(22));

    // Row 5 (grp=30, val=10): range_running=25, peer_sum=10, suffix=10
    assert_eq!(rows[4][1], SqlValue::Int(25));
    assert_eq!(rows[4][3], SqlValue::Int(10));
    assert_eq!(rows[4][4], SqlValue::Int(10));
}

#[test]
fn window_first_value_last_value_min_max_with_frames_and_partitions() {
    let engine = Engine::new();
    let rs = run(
        &engine,
        "SELECT
             dept,
             seq,
             FIRST_VALUE(val) OVER (
                 PARTITION BY dept ORDER BY seq
                 ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING
             ) AS win_first,
             LAST_VALUE(val) OVER (
                 PARTITION BY dept ORDER BY seq
                 ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
             ) AS part_last,
             LAST_VALUE(val) OVER (
                 PARTITION BY dept ORDER BY seq
             ) AS default_last,
             MIN(val) OVER (
                 PARTITION BY dept ORDER BY seq
                 ROWS BETWEEN 1 PRECEDING AND CURRENT ROW
             ) AS win_min,
             MAX(val) OVER (
                 PARTITION BY dept ORDER BY seq
                 ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING
             ) AS win_max
         FROM (VALUES
             ('A', 1, 100),
             ('A', 2, 50),
             ('A', 3, 200),
             ('B', 1, 10),
             ('B', 2, 30)
         ) AS t(dept, seq, val)
         ORDER BY dept, seq",
    );
    assert_eq!(
        rs.rows,
        vec![
            vec![
                SqlValue::String("A".to_owned()),
                SqlValue::Int(1),
                SqlValue::Int(100),
                SqlValue::Int(200),
                SqlValue::Int(100),
                SqlValue::Int(100),
                SqlValue::Int(100),
            ],
            vec![
                SqlValue::String("A".to_owned()),
                SqlValue::Int(2),
                SqlValue::Int(100),
                SqlValue::Int(200),
                SqlValue::Int(50),
                SqlValue::Int(50),
                SqlValue::Int(200),
            ],
            vec![
                SqlValue::String("A".to_owned()),
                SqlValue::Int(3),
                SqlValue::Int(50),
                SqlValue::Int(200),
                SqlValue::Int(200),
                SqlValue::Int(50),
                SqlValue::Int(200),
            ],
            vec![
                SqlValue::String("B".to_owned()),
                SqlValue::Int(1),
                SqlValue::Int(10),
                SqlValue::Int(30),
                SqlValue::Int(10),
                SqlValue::Int(10),
                SqlValue::Int(30),
            ],
            vec![
                SqlValue::String("B".to_owned()),
                SqlValue::Int(2),
                SqlValue::Int(10),
                SqlValue::Int(30),
                SqlValue::Int(30),
                SqlValue::Int(10),
                SqlValue::Int(30),
            ],
        ]
    );
}

#[test]
fn window_range_rejects_numeric_offsets_and_invalid_bounds() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    // SQL Server only allows UNBOUNDED and CURRENT ROW in a RANGE frame.
    let err = engine
        .execute(
            &mut session,
            "SELECT SUM(x) OVER (ORDER BY x RANGE BETWEEN 5 PRECEDING AND 5 FOLLOWING) FROM (VALUES (1)) AS t(x)",
        )
        .error
        .expect("numeric RANGE offsets should error");
    assert_eq!(err.number, 4194);
    let err = engine
        .execute(
            &mut session,
            "SELECT SUM(x) OVER (ORDER BY x ROWS BETWEEN UNBOUNDED FOLLOWING AND CURRENT ROW) FROM (VALUES (1)) AS t(x)",
        )
        .error
        .expect("UNBOUNDED FOLLOWING as start should error");
    assert_eq!(err.number, 4191);

    let err = engine
        .execute(
            &mut session,
            "SELECT SUM(x) OVER (ORDER BY x ROWS BETWEEN CURRENT ROW AND UNBOUNDED PRECEDING) FROM (VALUES (1)) AS t(x)",
        )
        .error
        .expect("UNBOUNDED PRECEDING as end should error");
    assert_eq!(err.number, 4192);

    let err = engine
        .execute(
            &mut session,
            "SELECT SUM(x) OVER (ORDER BY x ROWS BETWEEN 1 FOLLOWING AND CURRENT ROW) FROM (VALUES (1)) AS t(x)",
        )
        .error
        .expect("a FOLLOWING start with a CURRENT ROW end should error");
    assert_eq!(err.number, 102);
}
