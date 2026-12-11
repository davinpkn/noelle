//! Geography values: `GEOGRAPHY::Point`, `.STDistance` and the text fallback.
//!
//! These are C17 and C18 of the real-corpus feature: the distance is haversine
//! metres on the sphere SQL Server documents, and a selected geography never
//! reaches a client as an unsupported type — the TDS writer advertises the
//! column as `nvarchar(max)` and sends the documented `POINT(lon lat)` text
//! (see `crates/noelle-tds/src/types.rs` and `docs/COMPATIBILITY.md`).

use noelle_engine::catalog::{Catalog, Table, TableColumn};
use noelle_engine::{Engine, Session};
use noelle_types::{Column, MAX_LENGTH, ResultSet, SqlType, SqlValue};

/// Mean Earth radius in metres that `STDistance` uses. SQL Server's
/// `geography` distance is on this sphere; the test recomputes the expected
/// value independently rather than trusting the implementation twice.
const EARTH_RADIUS_METRES: f64 = 6_371_008.8;

fn int(name: &str) -> Column {
    Column::not_null(name, SqlType::Int)
}

fn float(name: &str) -> Column {
    Column::not_null(name, SqlType::Float)
}

fn geography(name: &str) -> Column {
    Column::not_null(name, SqlType::Geography)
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
        "site",
        vec![int("id"), float("lat"), float("lon")],
        vec![
            vec![SqlValue::Int(1), SqlValue::Float(0.0), SqlValue::Float(0.0)],
            vec![SqlValue::Int(2), SqlValue::Float(0.0), SqlValue::Float(1.0)],
            vec![
                SqlValue::Int(3),
                SqlValue::Float(45.0),
                SqlValue::Float(0.0),
            ],
        ],
    ));
    database.insert_table(table(
        "poi",
        vec![int("id"), geography("location")],
        vec![vec![
            SqlValue::Int(10),
            SqlValue::geography_point(0.0, 1.0, 4326),
        ]],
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
    run(engine, sql).rows[0][0].clone()
}

fn float_of(value: &SqlValue) -> f64 {
    match value {
        SqlValue::Float(value) => *value,
        other => panic!("expected a float, got {other:?}"),
    }
}

fn ints(result: &ResultSet, column: usize) -> Vec<i32> {
    result
        .rows
        .iter()
        .map(|row| match row[column] {
            SqlValue::Int(value) => value,
            ref other => panic!("expected an int, got {other:?}"),
        })
        .collect()
}

/// C17: one degree of longitude at the equator is 111 319.49 m to within 1%,
/// and the engine's answer is the haversine on the documented sphere.
#[test]
fn point_distance_is_haversine() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT GEOGRAPHY::Point(0, 0, 4326).STDistance(GEOGRAPHY::Point(0, 1, 4326)) AS metres",
    );
    assert_eq!(result.columns[0].data_type, SqlType::Float);
    let distance = float_of(&result.rows[0][0]);

    // The check's stated tolerance, against the constant the acceptance
    // criterion names.
    assert!(
        (distance - 111_319.49).abs() / 111_319.49 < 0.01,
        "one degree of longitude at the equator must be within 1% of 111319.49 m, got {distance}"
    );

    // ...and the exact haversine on the documented sphere, computed here
    // independently: 2R·asin(sin(Δλ/2)) with Δλ = 1° and both points on the
    // equator.
    let expected = 2.0 * EARTH_RADIUS_METRES * (0.5_f64.to_radians().sin()).asin();
    assert!(
        (distance - expected).abs() < 1e-6,
        "expected the haversine result {expected} m, got {distance} m"
    );

    // A degree of longitude shrinks by cos(latitude); a formula that ignored
    // latitude would fail this.
    let north = float_of(&scalar(
        &engine,
        "SELECT GEOGRAPHY::Point(45, 0, 4326).STDistance(GEOGRAPHY::Point(45, 1, 4326))",
    ));
    let expected_north = 2.0
        * EARTH_RADIUS_METRES
        * (45.0_f64.to_radians().cos() * 0.5_f64.to_radians().sin()).asin();
    assert!(
        (north - expected_north).abs() < 1e-6,
        "expected {expected_north} m at 45° latitude, got {north} m"
    );
    assert!(
        north < distance,
        "a degree of longitude at 45° must be shorter than at the equator"
    );

    // A point is at distance zero from itself, and a NULL coordinate makes the
    // whole expression NULL instead of an error.
    assert_eq!(
        scalar(
            &engine,
            "SELECT GEOGRAPHY::Point(10, 20, 4326).STDistance(GEOGRAPHY::Point(10, 20, 4326))",
        ),
        SqlValue::Float(0.0)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT GEOGRAPHY::Point(NULL, 0, 4326).STDistance(GEOGRAPHY::Point(0, 1, 4326))",
        ),
        SqlValue::Null
    );
}

/// C18: a geography value selected to a client is a documented text fallback,
/// never an unsupported-type error.
#[test]
fn geography_wire_fallback() {
    let engine = fixture();

    // The engine keeps the type; the codec writes it as `nvarchar(max)` text.
    let selected = run(&engine, "SELECT GEOGRAPHY::Point(0, 1, 4326) AS location");
    assert_eq!(selected.columns[0].name, "location");
    assert_eq!(selected.columns[0].data_type, SqlType::Geography);
    assert_eq!(
        selected.rows[0][0],
        SqlValue::Geography {
            lat: 0.0,
            lon: 1.0,
            srid: 4326
        }
    );
    assert_eq!(selected.rows[0][0].to_display_string(), "POINT(1 0)");

    // A client that asks for text gets exactly the documented form.
    let text = run(
        &engine,
        "SELECT CAST(GEOGRAPHY::Point(0, 1, 4326) AS nvarchar(max)) AS location",
    );
    assert_eq!(
        text.columns[0].data_type,
        SqlType::NVarChar { length: MAX_LENGTH }
    );
    assert_eq!(text.rows[0][0], SqlValue::String("POINT(1 0)".to_owned()));

    // The stored-column path — what a view or derived table exposes — encodes
    // the same way.
    let stored = run(&engine, "SELECT id, location FROM poi");
    assert_eq!(stored.columns[1].data_type, SqlType::Geography);
    assert_eq!(stored.rows[0][1], SqlValue::geography_point(0.0, 1.0, 4326));
    assert_eq!(stored.rows[0][1].to_display_string(), "POINT(1 0)");
}

/// The corpus calls the constructor with table columns, in projections, in
/// filters and through `CROSS APPLY`; all three shapes must work.
#[test]
fn accessor_chain_in_projection_filter_and_apply() {
    let engine = fixture();

    let projected = run(
        &engine,
        "SELECT s.id AS id, \
                GEOGRAPHY::Point(s.lat, s.lon, 4326).STDistance(GEOGRAPHY::Point(0, 0, 4326)) AS metres \
         FROM site s \
         WHERE GEOGRAPHY::Point(s.lat, s.lon, 4326).STDistance(GEOGRAPHY::Point(0, 0, 4326)) < 200000 \
         ORDER BY s.id",
    );
    assert_eq!(ints(&projected, 0), vec![1, 2]);
    assert_eq!(float_of(&projected.rows[0][1]), 0.0);
    let one_degree = 2.0 * EARTH_RADIUS_METRES * (0.5_f64.to_radians().sin()).asin();
    assert!((float_of(&projected.rows[1][1]) - one_degree).abs() < 1e-6);

    // A method on a stored geography column, without a constructor receiver.
    let stored = run(
        &engine,
        "SELECT id FROM poi \
         WHERE location.STDistance(GEOGRAPHY::Point(0, 0, 4326)) < 200000",
    );
    assert_eq!(ints(&stored, 0), vec![10]);

    // The corpus's distance-through-a-derived-table shape: a correlated
    // `CROSS APPLY` whose projected value is the accessor chain.
    let applied = run(
        &engine,
        "SELECT s.id AS id, near.metres AS metres \
         FROM site s \
         CROSS APPLY ( \
             SELECT TOP 1 GEOGRAPHY::Point(s.lat, s.lon, 4326).STDistance(p.location) AS metres \
             FROM poi p \
             ORDER BY GEOGRAPHY::Point(s.lat, s.lon, 4326).STDistance(p.location) \
         ) near \
         ORDER BY s.id",
    );
    assert_eq!(ints(&applied, 0), vec![1, 2, 3]);
    assert_eq!(float_of(&applied.rows[0][1]), one_degree);
    assert_eq!(float_of(&applied.rows[1][1]), 0.0);
    assert!(float_of(&applied.rows[2][1]) > 1_000_000.0);
}

/// The corpus also stores a point in a session variable and measures from it,
/// which goes through the statement executor rather than the relational one.
#[test]
fn variable_receiver_method_call() {
    let engine = fixture();
    let result = run(
        &engine,
        "DECLARE @g geography;\n\
         SET @g = GEOGRAPHY::Point(0, 1, 4326);\n\
         SELECT @g.STDistance(GEOGRAPHY::Point(0, 0, 4326)) AS metres",
    );
    let expected = 2.0 * EARTH_RADIUS_METRES * (0.5_f64.to_radians().sin()).asin();
    assert!((float_of(&result.rows[0][0]) - expected).abs() < 1e-6);
}
