//! Repeat a SQL batch against a fresh, in-memory engine per sample.
#![forbid(unsafe_code)]

use std::error::Error;
use std::time::Instant;

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

const TALLY: &str = "
    DECLARE @tally TABLE (n INT PRIMARY KEY);
    INSERT INTO @tally (n)
    SELECT TOP (20000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL))
    FROM sys.all_objects a CROSS JOIN sys.all_objects b;
    SELECT COUNT(*), MIN(n), MAX(n) FROM @tally;";

const CORRELATED: &str = "
    WITH ticks AS (
        SELECT TOP (10000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n
        FROM sys.all_columns a CROSS JOIN sys.all_columns b
    )
    SELECT COUNT(*) FROM ticks
    WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.id = ticks.n + 1);";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (schema, batch, expected) = match args.as_slice() {
        [] => (
            (0..1000)
                .map(|i| format!("CREATE TABLE t{i} (id INT);\n"))
                .collect(),
            TALLY.to_owned(),
            Some(vec![
                SqlValue::Int(20000),
                SqlValue::Int(1),
                SqlValue::Int(20000),
            ]),
        ),
        [mode] if mode == "correlated" => (
            "CREATE TABLE events (id INT PRIMARY KEY);\nINSERT INTO events VALUES (2), (3);"
                .to_owned(),
            CORRELATED.to_owned(),
            Some(vec![SqlValue::Int(9998)]),
        ),
        [schema, sql] => (
            std::fs::read_to_string(schema)?,
            std::fs::read_to_string(sql)?,
            None,
        ),
        _ => return Err("usage: profile [correlated | schema.sql batch.sql]".into()),
    };
    let mut samples = Vec::new();
    for _ in 0..5 {
        let engine = Engine::new();
        engine.load_schema("demo", &schema)?;
        let mut session = Session::new("demo", "sa");
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(std::io::stderr)
                .finish(),
        );
        let start = Instant::now();
        let outcome = engine.execute(&mut session, &batch);
        let elapsed = start.elapsed();
        if let Some(error) = outcome.error {
            return Err(error.into());
        }
        if let Some(expected) = &expected {
            assert_eq!(outcome.result_sets[0].rows, std::slice::from_ref(expected));
        }
        println!(
            "batch={elapsed:?} affected={} result_sets={} result_rows={}",
            outcome.rows_affected,
            outcome.result_sets.len(),
            outcome
                .result_sets
                .iter()
                .map(|set| set.rows.len())
                .sum::<usize>()
        );
        samples.push(elapsed);
    }
    samples.sort();
    println!("median={:?}", samples[samples.len() / 2]);
    Ok(())
}
