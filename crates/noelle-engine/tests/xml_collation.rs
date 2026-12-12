//! XML and per-expression collation acceptance tests (C13-C16).
//!
//! The XML shapes are the ones the reference corpus uses: `.nodes('/M')`
//! followed by `.value('.', type)`, and `FOR XML PATH('')` as a string
//! aggregator. The collation modes are the names the corpus writes.

use noelle_engine::catalog::{Catalog, Table, TableColumn};
use noelle_engine::{Engine, Session};
use noelle_types::{Column, ResultSet, SqlType, SqlValue};

fn int(name: &str) -> Column {
    Column::not_null(name, SqlType::Int)
}

fn varchar(name: &str, length: u16) -> Column {
    Column::not_null(name, SqlType::VarChar { length })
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
    catalog
        .database_mut("demo")
        .expect("demo")
        .insert_table(table(
            "letter",
            vec![int("seq"), varchar("value", 10)],
            vec![
                vec![SqlValue::Int(1), SqlValue::String("a".to_owned())],
                vec![SqlValue::Int(2), SqlValue::String("b".to_owned())],
                vec![SqlValue::Int(3), SqlValue::String("c".to_owned())],
            ],
        ));
    Engine::with_catalog(catalog)
}

fn run(engine: &Engine, sql: &str) -> ResultSet {
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(&mut session, sql);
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

/// C13: `CAST('<M>1</M><M>2</M>' AS XML).nodes('/M')` expands one row per
/// element and `.value('.', 'INT')` reads each node as a typed value.
#[test]
fn xml_nodes_value_split() {
    let engine = fixture();

    // The document survives the cast; the plan's representation is the text.
    assert_eq!(
        scalar(&engine, "SELECT CAST('<M>1</M><M>2</M>' AS XML)"),
        SqlValue::Xml("<M>1</M><M>2</M>".to_owned())
    );

    let result = run(
        &engine,
        "SELECT n.v.value('.', 'INT') AS number \
         FROM (SELECT CAST('<M>1</M><M>2</M>' AS XML) AS cvs) AS col \
         CROSS APPLY col.cvs.nodes('/M') AS n(v) \
         ORDER BY number",
    );
    assert_eq!(
        result.rows,
        vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)],]
    );
    assert_eq!(result.columns.len(), 1);
    assert_eq!(
        result.columns[0].data_type,
        SqlType::Int,
        "the declared value() type is the column type"
    );

    // The same expansion with the corpus's BIGINT shape, and a boolean that
    // proves the split produced exactly the two nodes.
    let result = run(
        &engine,
        "SELECT n.v.value('.', 'BIGINT') AS number \
         FROM (SELECT CAST('<M>1</M><M>2</M>' AS XML) AS cvs) AS col \
         CROSS APPLY col.cvs.nodes('/M') AS n(v)",
    );
    assert_eq!(
        result.rows,
        vec![vec![SqlValue::BigInt(1)], vec![SqlValue::BigInt(2)],]
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT CASE WHEN COUNT(*) = 2 THEN 1 ELSE 0 END \
             FROM (SELECT CAST('<M>1</M><M>2</M>' AS XML) AS cvs) AS col \
             CROSS APPLY col.cvs.nodes('/M') AS n(v)"
        ),
        SqlValue::Int(1)
    );
}

/// `FOR XML PATH('')` renders `varbinary` as base64, not hex: a photo column
/// read back through the corpus's `STUFF(… FOR XML PATH(''))` idiom must keep
/// its base64 padding.
#[test]
fn for_xml_path_renders_binary_as_base64() {
    let engine = fixture();
    let outcome = engine.execute(
        &mut Session::new("demo", "sa"),
        "CREATE TABLE dbo.photo (seq int NOT NULL, body varbinary(20) NOT NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    for (seq, body) in [(1, "FFD8FFE0"), (2, "4142"), (3, "41")] {
        let outcome = engine.execute(
            &mut Session::new("demo", "sa"),
            &format!("INSERT INTO dbo.photo (seq, body) VALUES ({seq}, 0x{body})"),
        );
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let result = run(
        &engine,
        "SELECT STUFF((SELECT body FROM photo ORDER BY seq FOR XML PATH('')), 1, 0, '')",
    );
    // Each value keeps the element tag its column name gives it; the
    // corpus strips them with REPLACE. The bytes inside are base64.
    assert_eq!(
        result.rows[0][0],
        SqlValue::String("<body>/9j/4A==</body><body>QUI=</body><body>QQ==</body>".to_owned())
    );
}
/// C14: `FOR XML PATH('')` concatenates the selected values into one string;
/// a non-empty path wraps each row in that element.
#[test]
fn for_xml_path_concatenates() {
    let engine = fixture();

    // `[text()]` is the corpus's alias: the value is emitted without a tag.
    let result = run(
        &engine,
        "SELECT (SELECT value AS [text()] FROM letter ORDER BY seq FOR XML PATH('')) AS csv",
    );
    assert_eq!(result.rows, vec![vec![SqlValue::String("abc".to_owned())]]);
    assert_eq!(
        result.columns[0].data_type,
        SqlType::NVarChar {
            length: noelle_types::MAX_LENGTH
        }
    );

    // An empty path joins the rows with no separator, which is what the
    // corpus's `STUFF((SELECT … FOR XML PATH('')), 1, 1, '')` relies on.
    assert_eq!(
        scalar(
            &engine,
            "SELECT (SELECT ',' + value AS [text()] FROM letter ORDER BY seq FOR XML PATH(''))"
        ),
        SqlValue::String(",a,b,c".to_owned())
    );

    // A column with no name is inlined like `[text()]`.
    assert_eq!(
        scalar(
            &engine,
            "SELECT STUFF((SELECT ',' + value FROM letter ORDER BY seq FOR XML PATH('')), 1, 1, '')"
        ),
        SqlValue::String("a,b,c".to_owned())
    );

    // A path element wraps each row.
    assert_eq!(
        scalar(
            &engine,
            "SELECT (SELECT value FROM letter ORDER BY seq FOR XML PATH('row'))"
        ),
        SqlValue::String(
            "<row><value>a</value></row><row><value>b</value></row><row><value>c</value></row>"
                .to_owned()
        )
    );

    // With no path argument SQL Server names each row element `row`.
    assert_eq!(
        scalar(
            &engine,
            "SELECT (SELECT value FROM letter WHERE seq = 1 FOR XML PATH)"
        ),
        SqlValue::String("<row><value>a</value></row>".to_owned())
    );
}

/// C15: `Latin1_General_CI_AI` folds case and accents.
#[test]
fn collate_ci_ai_matches_accent() {
    let engine = fixture();

    assert_eq!(
        scalar(
            &engine,
            "SELECT CASE WHEN 'Água' COLLATE Latin1_General_CI_AI = 'agua' THEN 1 ELSE 0 END"
        ),
        SqlValue::Int(1)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE Latin1_General_CI_AI = 'agua'"
        ),
        SqlValue::Bit(true)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'ÉBANO' COLLATE Latin1_General_CI_AI = 'ebano'"
        ),
        SqlValue::Bit(true)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Über' COLLATE Latin1_General_CI_AI = 'uber'"
        ),
        SqlValue::Bit(true)
    );

    // The corpus's CP1251 name is the accent-insensitive alias.
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE sql_latin1_general_cp1251_ci_as = 'agua'"
        ),
        SqlValue::Bit(true)
    );

    // The server default stays accent-sensitive: `COLLATE` is scoped to the
    // expression, it does not change the database collation.
    assert_eq!(
        scalar(&engine, "SELECT 'Água' = 'agua'"),
        SqlValue::Bit(false)
    );

    // The collation reaches a predicate as well as the select list.
    assert_eq!(
        scalar(
            &engine,
            "SELECT COUNT(*) FROM letter \
             WHERE value COLLATE Latin1_General_CI_AI = 'A'"
        ),
        SqlValue::Int(1)
    );
}

/// C16: `Latin1_General_CS_AS` keeps case and accents significant.
#[test]
fn collate_cs_as_is_case_sensitive() {
    let engine = fixture();

    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE Latin1_General_CS_AS = 'agua'"
        ),
        SqlValue::Bit(false)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE Latin1_General_CS_AS = 'Água'"
        ),
        SqlValue::Bit(true)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE Latin1_General_CS_AS = 'água'"
        ),
        SqlValue::Bit(false)
    );

    // Case-insensitive but accent-sensitive, which is the `CI_AS` default.
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE Latin1_General_CI_AS = 'ÁGUA'"
        ),
        SqlValue::Bit(true)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE Latin1_General_CI_AS = 'agua'"
        ),
        SqlValue::Bit(false)
    );

    // The corpus's explicit `SQL_Latin1_General_CP1_CI_AS` name behaves the
    // same as the server default.
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE SQL_Latin1_General_CP1_CI_AS = 'ÁGUA'"
        ),
        SqlValue::Bit(true)
    );
    assert_eq!(
        scalar(
            &engine,
            "SELECT 'Água' COLLATE SQL_Latin1_General_CP1_CI_AS = 'agua'"
        ),
        SqlValue::Bit(false)
    );
}

#[test]
fn xml_value_reads_a_child_path_and_query_dot_is_identity() {
    let engine = fixture();
    let result = run(
        &engine,
        "SELECT n.v.value('c[1]', 'INT') AS number \
         FROM (SELECT CAST('<root><row><c>7</c><c>8</c></row></root>' AS XML) AS doc) AS d \
         CROSS APPLY d.doc.nodes('/root/row') AS n(v)",
    );
    assert_eq!(result.rows, vec![vec![SqlValue::Int(7)]]);

    let result = run(
        &engine,
        "SELECT CAST(n.v.query('.') AS nvarchar(max)) AS node \
         FROM (SELECT CAST('<root><row><c>7</c></row></root>' AS XML) AS doc) AS d \
         CROSS APPLY d.doc.nodes('/root/row') AS n(v)",
    );
    assert_eq!(
        result.rows,
        vec![vec![SqlValue::String("<c>7</c>".to_owned())]]
    );
}

#[test]
fn xml_nodes_accepts_a_xml_variable() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "DECLARE @xml XML = '<root><row>a</row></root><root><row>b</row></root>'; \
         SELECT Tbl.Col.value('row[1]', 'varchar(max)') AS row_text \
         FROM @xml.nodes('//root') Tbl (Col)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::String("a".to_owned())],
            vec![SqlValue::String("b".to_owned())],
        ]
    );
}
