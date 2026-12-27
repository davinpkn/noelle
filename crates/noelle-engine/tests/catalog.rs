//! Catalog and schema-loader acceptance tests for slice S2 (C10-C14).

use std::fs;
use std::path::Path;

use noelle_engine::catalog::RoutineKind;
use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn example_schema() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/example.sql");
    fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("{} is readable: {error}", path.display());
    })
}

fn engine_with_example() -> Engine {
    let engine = Engine::new();
    engine
        .load_schema("demo", &example_schema())
        .expect("schema/example.sql loads without error");
    engine
}

fn session() -> Session {
    Session::new("demo", "sa")
}

fn scalar(outcome: &noelle_engine::BatchOutcome) -> &SqlValue {
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    &outcome.result_sets[0].rows[0][0]
}

#[test]
fn sys_tables_matches_schema() {
    let engine = engine_with_example();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) AS table_count FROM sys.tables",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let result = &outcome.result_sets[0];
    assert_eq!(result.columns[0].name, "table_count");
    assert_eq!(result.rows, vec![vec![SqlValue::Int(6)]]);

    let declared = example_schema().matches("CREATE TABLE").count();
    assert_eq!(declared, 6, "the example declares six tables");
    let count = match scalar(&outcome) {
        SqlValue::Int(count) => usize::try_from(*count).expect("non-negative"),
        other => panic!("COUNT(*) returned {other:?}"),
    };
    assert_eq!(count, declared);

    let outcome = engine.execute(&mut session, "SELECT name FROM sys.tables");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut names: Vec<String> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match &row[0] {
            SqlValue::String(name) => name.clone(),
            other => panic!("sys.tables.name returned {other:?}"),
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "category",
            "gadget",
            "gadget_part",
            "shipment",
            "shipment_line",
            "widget",
        ]
    );
}

#[test]
fn identity_assigns_sequence() {
    let engine = engine_with_example();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.widget (widget_name, category_id) VALUES ('alpha', 1)\n\
         INSERT INTO dbo.widget (widget_name, category_id) VALUES ('beta', 2)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.rows_affected, 2);

    let outcome = engine.execute(
        &mut session,
        "SELECT widget_id, widget_name FROM dbo.widget",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::String("alpha".to_owned())],
            vec![SqlValue::Int(2), SqlValue::String("beta".to_owned())],
        ]
    );
}

#[test]
fn information_schema_columns() {
    let engine = engine_with_example();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "SELECT COLUMN_NAME, DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
         WHERE TABLE_NAME = 'widget'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(String, String)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::String(name), SqlValue::String(data_type)) => {
                (name.clone(), data_type.clone())
            }
            other => panic!("INFORMATION_SCHEMA.COLUMNS returned {other:?}"),
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("widget_id".to_owned(), "int".to_owned()),
            ("widget_name".to_owned(), "varchar".to_owned()),
            ("category_id".to_owned(), "int".to_owned()),
            ("price".to_owned(), "decimal".to_owned()),
            ("created_at".to_owned(), "datetime".to_owned()),
            ("is_active".to_owned(), "bit".to_owned()),
        ]
    );
}

#[test]
fn two_part_name_is_case_insensitive() {
    let engine = engine_with_example();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "INSERT INTO DBO.WIDGET (Widget_Name, Category_Id) VALUES ('mixed', 3)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT widget_name FROM dbo.WiDgEt");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("mixed".to_owned())]]
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) AS n FROM DBO.widget WHERE WIDGET_NAME = 'MIXED'",
    );
    assert_eq!(scalar(&outcome), &SqlValue::Int(1));
}

#[test]
fn catalog_stores_ddl_objects() {
    let engine = engine_with_example();
    let catalog = engine.catalog();
    let database = catalog.database("demo").expect("demo exists");

    let widget = database.table("dbo.widget").expect("widget exists");
    let identity = widget.columns[0]
        .identity
        .expect("widget_id is an identity column");
    assert_eq!((identity.seed, identity.increment), (1, 1));
    assert_eq!(
        widget.primary_key.as_ref().map(|key| key.columns.clone()),
        Some(vec!["widget_id".to_owned()])
    );
    assert_eq!(widget.foreign_keys.len(), 1);
    assert_eq!(widget.foreign_keys[0].referenced_table, "dbo.category");
    assert_eq!(widget.indexes.len(), 1);
    assert_eq!(widget.indexes[0].name, "ix_widget_name");
    assert!(
        widget.columns[4].default.is_some(),
        "created_at has a default"
    );

    let category = database.table("dbo.category").expect("category exists");
    assert_eq!(category.uniques.len(), 1);
    assert_eq!(
        category.uniques[0].columns,
        vec!["category_code".to_owned()]
    );

    let view = database.view("dbo.widget_catalog").expect("view exists");
    assert_eq!(view.columns.len(), 0);
    let noelle_engine::ir::SetExpr::Select(select) = &view.query.body else {
        panic!("a view body is a SELECT");
    };
    assert!(!select.projection.is_empty());

    let label = database
        .routine("dbo.gadget_label")
        .expect("function exists");
    assert_eq!(label.kind, RoutineKind::ScalarFunction);
    assert!(label.returns.is_some());
    assert_eq!(label.parameters.len(), 1);
    assert!(!label.body.is_empty());

    assert_eq!(
        database
            .routine("dbo.list_widgets")
            .expect("read procedure exists")
            .kind,
        RoutineKind::Procedure
    );
    assert_eq!(
        database
            .routine("dbo.add_widget")
            .expect("write procedure exists")
            .kind,
        RoutineKind::Procedure
    );
}

#[test]
fn create_table_accepts_declared_types() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.all_types (\n\
         \x20   c_tinyint tinyint NOT NULL,\n\
         \x20   c_smallint smallint NOT NULL,\n\
         \x20   c_int int NOT NULL,\n\
         \x20   c_bigint bigint NOT NULL,\n\
         \x20   c_bit bit NOT NULL,\n\
         \x20   c_decimal decimal(12,3) NOT NULL,\n\
         \x20   c_money money NOT NULL,\n\
         \x20   c_smallmoney smallmoney NOT NULL,\n\
         \x20   c_real real NOT NULL,\n\
         \x20   c_float float NOT NULL,\n\
         \x20   c_char char(4) NOT NULL,\n\
         \x20   c_varchar varchar(20) NOT NULL,\n\
         \x20   c_nchar nchar(4) NOT NULL,\n\
         \x20   c_nvarchar nvarchar(20) NOT NULL,\n\
         \x20   c_binary binary(4) NOT NULL,\n\
         \x20   c_varbinary varbinary(20) NOT NULL,\n\
         \x20   c_date date NOT NULL,\n\
         \x20   c_time time(3) NOT NULL,\n\
         \x20   c_datetime datetime NOT NULL,\n\
         \x20   c_datetime2 datetime2(3) NOT NULL,\n\
         \x20   c_smalldatetime smalldatetime NOT NULL,\n\
         \x20   c_uniqueidentifier uniqueidentifier NOT NULL,\n\
         \x20   c_xml xml NOT NULL\n\
         )",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let catalog = engine.catalog();
    let table = catalog
        .database("demo")
        .and_then(|database| database.table("dbo.all_types"))
        .expect("all_types exists");
    let types: Vec<noelle_types::SqlType> = table
        .columns
        .iter()
        .map(|column| column.data_type)
        .collect();
    assert_eq!(
        types,
        vec![
            noelle_types::SqlType::TinyInt,
            noelle_types::SqlType::SmallInt,
            noelle_types::SqlType::Int,
            noelle_types::SqlType::BigInt,
            noelle_types::SqlType::Bit,
            noelle_types::SqlType::Decimal {
                precision: 12,
                scale: 3
            },
            noelle_types::SqlType::Money,
            noelle_types::SqlType::SmallMoney,
            noelle_types::SqlType::Real,
            noelle_types::SqlType::Float,
            noelle_types::SqlType::Char { length: 4 },
            noelle_types::SqlType::VarChar { length: 20 },
            noelle_types::SqlType::NChar { length: 4 },
            noelle_types::SqlType::NVarChar { length: 20 },
            noelle_types::SqlType::Binary { length: 4 },
            noelle_types::SqlType::VarBinary { length: 20 },
            noelle_types::SqlType::Date,
            noelle_types::SqlType::Time { scale: 3 },
            noelle_types::SqlType::DateTime,
            noelle_types::SqlType::DateTime2 { scale: 3 },
            noelle_types::SqlType::SmallDateTime,
            noelle_types::SqlType::UniqueIdentifier,
            noelle_types::SqlType::Xml,
        ]
    );
}

#[test]
fn drop_removes_objects() {
    let engine = engine_with_example();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "DROP VIEW dbo.widget_catalog\nDROP PROCEDURE dbo.add_widget\nDROP TABLE dbo.shipment_line",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let catalog = engine.catalog();
    let database = catalog.database("demo").expect("demo exists");
    assert!(database.view("dbo.widget_catalog").is_none());
    assert!(database.routine("dbo.add_widget").is_none());
    assert!(database.table("dbo.shipment_line").is_none());
    assert!(database.table("dbo.widget").is_some());
}

#[test]
fn object_id_joins_metadata_views() {
    let engine = engine_with_example();
    let mut session = session();

    // `OBJECT_ID` must return the same id the metadata sources report, or a
    // migration's `IF NOT EXISTS (SELECT … WHERE object_id = OBJECT_ID(…))`
    // never matches.
    let outcome = engine.execute(
        &mut session,
        "SELECT t.name, c.name FROM sys.tables t \
         JOIN sys.columns c ON c.object_id = t.object_id \
         WHERE t.object_id = OBJECT_ID('widget')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows.len(), 6, "widget has six columns");
    assert!(
        rows.iter()
            .all(|row| row[0] == SqlValue::String("widget".to_owned()))
    );

    let outcome = engine.execute(&mut session, "SELECT OBJECT_ID('missing') AS id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Null);
}

#[test]
fn information_schema_tables_lists_tables_and_views() {
    let engine = engine_with_example();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "SELECT TABLE_NAME, TABLE_TYPE FROM INFORMATION_SCHEMA.TABLES \
         WHERE TABLE_NAME = 'widget_catalog'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("widget_catalog".to_owned()),
            SqlValue::String("VIEW".to_owned()),
        ]]
    );
}

#[test]
fn sys_indexes_reports_declared_indexes() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.t (id int NOT NULL, a int NOT NULL, b int NOT NULL, \
         CONSTRAINT pk_t PRIMARY KEY (id)) \
         CREATE INDEX ix_t_a ON dbo.t (a) \
         CREATE UNIQUE INDEX ux_t_b ON dbo.t (b)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The migration guard: "create the index only if it is not there yet".
    let outcome = engine.execute(
        &mut session,
        "IF NOT EXISTS ( \
             SELECT 1 FROM sys.indexes \
             WHERE name = 'ix_t_a' AND object_id = OBJECT_ID('t') \
         ) \
         BEGIN SELECT 'missing' AS state END \
         ELSE BEGIN SELECT 'present' AS state END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::String("present".to_owned())
    );

    let outcome = engine.execute(
        &mut session,
        "SELECT name, is_unique FROM sys.indexes WHERE object_id = OBJECT_ID('t') ORDER BY name",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(String, bool)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::String(name), SqlValue::Bit(unique)) => (name.clone(), *unique),
            other => panic!("sys.indexes returned {other:?}"),
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("ix_t_a".to_owned(), false),
            ("pk_t".to_owned(), true),
            ("ux_t_b".to_owned(), true),
        ]
    );
}

#[test]
fn sys_index_columns_reports_key_and_included_columns() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.t (id int NOT NULL, a int NOT NULL, b int NOT NULL, \
         CONSTRAINT pk_t PRIMARY KEY (id)) \
         CREATE INDEX ix_t_ab ON dbo.t (a, b) INCLUDE (id)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Kysely's migrator guard before CREATE INDEX.
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.index_columns ic \
         JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE ic.object_id = OBJECT_ID('t') AND ic.key_ordinal = 1 AND c.name = 'a'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));

    let outcome = engine.execute(
        &mut session,
        "SELECT c.name, ic.key_ordinal, ic.is_included_column \
         FROM sys.index_columns ic \
         JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE ic.object_id = OBJECT_ID('t') ORDER BY ic.index_id, ic.index_column_id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(String, u8, bool)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1], &row[2]) {
            (SqlValue::String(name), SqlValue::TinyInt(ordinal), SqlValue::Bit(included)) => {
                (name.clone(), *ordinal, *included)
            }
            other => panic!("sys.index_columns returned {other:?}"),
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("id".to_owned(), 1, false),
            ("a".to_owned(), 1, false),
            ("b".to_owned(), 2, false),
            ("id".to_owned(), 0, true),
        ]
    );
}

#[test]
fn sys_all_columns_feeds_the_ten_thousand_row_tally() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.all_columns AS a CROSS JOIN sys.all_columns AS b",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(10_000));
}

#[test]
fn columnproperty_reports_identity_and_nullability() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.t (id int IDENTITY NOT NULL, note nvarchar(20) NULL, \
         amount numeric(10,2) NOT NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT \
           COLUMNPROPERTY(OBJECT_ID('dbo.t'), 'id', 'IsIdentity'), \
           COLUMNPROPERTY(OBJECT_ID('dbo.t'), 'note', 'AllowsNull'), \
           COLUMNPROPERTY(OBJECT_ID('dbo.t'), 'amount', 'ColumnId'), \
           COLUMNPROPERTY(OBJECT_ID('dbo.t'), 'note', 'IsIdentity'), \
           COLUMNPROPERTY(OBJECT_ID('dbo.t'), 'missing', 'IsIdentity'), \
           COLUMNPROPERTY(999999, 'id', 'IsIdentity')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows[0],
        vec![
            SqlValue::Int(1),
            SqlValue::Int(1),
            SqlValue::Int(3),
            SqlValue::Int(0),
            SqlValue::Null,
            SqlValue::Null,
        ]
    );
}

#[test]
fn alter_table_adds_a_column_with_its_default() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.tenant (id int NOT NULL PRIMARY KEY) \
         INSERT INTO dbo.tenant (id) VALUES (1), (2)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "IF COL_LENGTH('tenant', 'feature_flags') IS NULL \
         BEGIN \
             ALTER TABLE tenant ADD feature_flags NVARCHAR(MAX) NOT NULL \
                 CONSTRAINT DF_tenant_feature_flags DEFAULT ('[]'); \
         END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Existing rows are backfilled with the declared default.
    let outcome = engine.execute(
        &mut session,
        "SELECT id, feature_flags FROM dbo.tenant ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows: Vec<(i32, String)> = outcome.result_sets[0]
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (SqlValue::Int(id), SqlValue::String(flags)) => (*id, flags.clone()),
            other => panic!("tenant returned {other:?}"),
        })
        .collect();
    assert_eq!(rows, vec![(1, "[]".to_owned()), (2, "[]".to_owned())]);

    // The guard now reports the column, and the default applies to new rows.
    let outcome = engine.execute(
        &mut session,
        "SELECT COL_LENGTH('tenant', 'feature_flags') AS len \
         INSERT INTO dbo.tenant (id) VALUES (3) \
         SELECT feature_flags FROM dbo.tenant WHERE id = 3",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(-1));
    assert_eq!(
        outcome.result_sets[1].rows[0][0],
        SqlValue::String("[]".to_owned())
    );
}

#[test]
fn alter_table_rejects_a_not_null_column_without_a_default() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.filled (id int NOT NULL) INSERT INTO dbo.filled (id) VALUES (1)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.filled ADD note varchar(10) NOT NULL",
    );
    let error = outcome.error.expect("the addition is refused");
    assert_eq!(error.number, 4901);
}

#[test]
fn filtered_index_is_catalog_metadata() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.leg (id int NOT NULL, current_flag char(1) NOT NULL) \
         CREATE INDEX ix_leg_current ON dbo.leg (id) INCLUDE (current_flag) WHERE current_flag = 'S'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT name, has_filter FROM sys.indexes WHERE object_id = OBJECT_ID('leg')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("ix_leg_current".to_owned()),
            SqlValue::Bit(true),
        ]]
    );

    // A filtered unique index would need row-level predicate enforcement.
    let outcome = engine.execute(
        &mut session,
        "CREATE UNIQUE INDEX ux_leg_current ON dbo.leg (id) WHERE current_flag = 'S'",
    );
    let error = outcome.error.expect("a unique filtered index is refused");
    assert_eq!(error.number, 51_000);
}

#[test]
fn alter_table_drops_a_named_constraint_then_the_column() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.tenant (id int NOT NULL) \
         ALTER TABLE tenant ADD flags nvarchar(20) NOT NULL \
             CONSTRAINT DF_tenant_flags DEFAULT ('{}') \
         INSERT INTO dbo.tenant (id) VALUES (1), (2)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The column still owns a default constraint, so dropping it first is
    // refused with the dependent-object message SQL Server uses.
    let outcome = engine.execute(&mut session, "ALTER TABLE tenant DROP COLUMN flags");
    let error = outcome
        .error
        .expect("the default constraint blocks the drop");
    assert_eq!(error.number, 5074, "{}", error.message);

    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE tenant DROP CONSTRAINT DF_tenant_flags; \
         ALTER TABLE tenant DROP COLUMN flags;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.tenant ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]]
    );
    let outcome = engine.execute(&mut session, "SELECT COL_LENGTH('tenant', 'flags') AS len");
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Null);
}

#[test]
fn identity_columns_join_object_name_and_ident_current() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.seeded (id int IDENTITY(5,2) NOT NULL, name varchar(10) NOT NULL) \
         INSERT INTO dbo.seeded (name) VALUES ('a')",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The seed script's guard: identity columns whose current value is 0.
    let outcome = engine.execute(
        &mut session,
        "SELECT OBJECT_NAME(object_id) AS table_name, IDENT_CURRENT('seeded') AS current_value \
         FROM sys.identity_columns \
         WHERE IDENT_CURRENT(OBJECT_NAME(object_id)) = CAST(5 AS NUMERIC(38, 0))",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("seeded".to_owned()),
            SqlValue::Decimal(rust_decimal::Decimal::from(5)),
        ]]
    );
}

#[test]
fn alter_table_adds_a_named_default_for_a_column() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.seeduser (id int NOT NULL, last_login datetime NULL) \
         INSERT INTO dbo.seeduser (id) VALUES (1)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The guard the seed uses before adding the constraint.
    let outcome = engine.execute(
        &mut session,
        "IF NOT EXISTS ( \
             SELECT 1 FROM sys.default_constraints dc \
             INNER JOIN sys.columns c \
                 ON c.object_id = dc.parent_object_id AND c.column_id = dc.parent_column_id \
             WHERE dc.parent_object_id = OBJECT_ID('seeduser') AND c.name = 'last_login' \
         ) \
         BEGIN \
             ALTER TABLE seeduser \
             ADD CONSTRAINT df_seeduser_last_login DEFAULT '20250115 12:00:00' FOR last_login; \
         END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Existing rows keep their NULL; a new row takes the default.
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.seeduser (id) VALUES (2) \
         SELECT id, last_login FROM dbo.seeduser ORDER BY id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows[0][1], SqlValue::Null);
    assert!(matches!(rows[1][1], SqlValue::DateTime(_)));

    let outcome = engine.execute(
        &mut session,
        "SELECT d.name FROM sys.default_constraints d \
         WHERE d.parent_object_id = OBJECT_ID('seeduser')",
    );
    assert_eq!(
        outcome.result_sets[0].rows,
        // The tokenizer upper-cases bare words, as SQL Server's parser does.
        vec![vec![SqlValue::String("DF_SEEDUSER_LAST_LOGIN".to_owned())]]
    );
}

#[test]
fn foreign_key_metadata_and_alter_table_add() {
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.parent (id int NOT NULL PRIMARY KEY) \
         CREATE TABLE dbo.child (id int NOT NULL PRIMARY KEY, parent_id int NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // The guard the migration uses to find an existing constraint by column.
    let outcome = engine.execute(
        &mut session,
        "SELECT fk.name FROM sys.foreign_keys fk \
         INNER JOIN sys.foreign_key_columns fkc \
             ON fkc.constraint_object_id = fk.object_id \
         INNER JOIN sys.columns child_col \
             ON child_col.object_id = fkc.parent_object_id \
            AND child_col.column_id = fkc.parent_column_id \
         WHERE fk.parent_object_id = OBJECT_ID('child') AND child_col.name = 'parent_id'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.result_sets[0].rows.is_empty());

    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.child WITH CHECK ADD CONSTRAINT fk_child_parent \
         FOREIGN KEY (parent_id) REFERENCES dbo.parent (id)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT fk.name FROM sys.foreign_keys fk \
         INNER JOIN sys.foreign_key_columns fkc \
             ON fkc.constraint_object_id = fk.object_id \
         INNER JOIN sys.columns child_col \
             ON child_col.object_id = fkc.parent_object_id \
            AND child_col.column_id = fkc.parent_column_id \
         WHERE fk.parent_object_id = OBJECT_ID('child') AND child_col.name = 'parent_id'",
    );
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("fk_child_parent".to_owned())]]
    );

    // The constraint is enforced.
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.child (id, parent_id) VALUES (1, 99)",
    );
    assert_eq!(
        outcome
            .error
            .expect("the foreign key refuses the row")
            .number,
        547
    );
}

#[test]
fn foreign_key_referential_actions_parse() {
    // The action is not enforced (the simulator has no cascading deletes), but
    // the statement must load, and `ON DELETE` must not be read as a statement.
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.parent (id int NOT NULL PRIMARY KEY) \
         CREATE TABLE dbo.child (id int NOT NULL PRIMARY KEY, parent_id int NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "ALTER TABLE dbo.child ADD CONSTRAINT fk_child_parent \
         FOREIGN KEY (parent_id) REFERENCES dbo.parent (id) ON DELETE CASCADE",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.foreign_keys WHERE parent_object_id = OBJECT_ID('child')",
    );
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
}

#[test]
fn sp_rename_renames_a_table_and_a_column() {
    // A test simulates a database failure by renaming the table away and back.
    let engine = Engine::new();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.config (id int NOT NULL, flag bit NULL) \
         INSERT INTO dbo.config (id, flag) VALUES (1, 1) \
         EXEC sp_rename 'config', 'config_off'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM dbo.config_off");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    let outcome = engine.execute(&mut session, "SELECT COUNT(*) FROM dbo.config");
    assert_eq!(outcome.error.expect("the old name is gone").number, 208);

    let outcome = engine.execute(
        &mut session,
        "EXEC sp_rename 'config_off', 'config'; \
         EXEC sp_rename 'config.flag', 'enabled'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(&mut session, "SELECT enabled FROM dbo.config");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Bit(true));
}

#[test]
fn sys_parameters_lists_a_procedures_parameters() {
    let engine = engine_with_example();
    let mut session = session();
    let outcome = engine.execute(
        &mut session,
        "CREATE PROCEDURE dbo.p_params @first int, @second varchar(10) = 'x' OUTPUT AS SELECT 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT name, parameter_id, is_output, has_default_value FROM sys.parameters \
         WHERE object_id = OBJECT_ID('p_params') ORDER BY parameter_id",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let rows = &outcome.result_sets[0].rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], SqlValue::String("@first".to_owned()));
    assert_eq!(rows[1][0], SqlValue::String("@second".to_owned()));
    assert_eq!(rows[1][1], SqlValue::Int(2));
    assert_eq!(rows[1][2], SqlValue::Bit(true));
    assert_eq!(rows[1][3], SqlValue::Bit(true));

    let outcome = engine.execute(
        &mut session,
        "SELECT COUNT(*) FROM sys.parameters WHERE object_id = OBJECT_ID('p_params') AND name = '@second'",
    );
    assert_eq!(scalar(&outcome), &SqlValue::Int(1));
}

#[test]
fn restore_filelistonly_disk_sql_sys_databases_and_reconfigure() {
    let engine = Engine::new();
    let mut session = session();

    // `sys.databases` reports the current and system databases.
    let outcome = engine.execute(
        &mut session,
        "SELECT name FROM sys.databases WHERE name = 'demo'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("demo".to_owned())]]
    );

    // `sp_configure` and `RECONFIGURE` are accepted as no-ops.
    let outcome = engine.execute(
        &mut session,
        "EXEC sp_configure 'show advanced options', 1; RECONFIGURE;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // A missing backup can still use its companion script.
    let dir = std::env::temp_dir().join(format!("noelle-restore-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    let bak_path = dir.join("sample_db.bak");
    let sql_path = dir.join("sample_db.sql");
    fs::write(
        &sql_path,
        "CREATE TABLE dbo.items (id int PRIMARY KEY, label varchar(20) NOT NULL);\nGO\n\
         INSERT INTO dbo.items (id, label) VALUES (1, 'restored');\n",
    )
    .expect("write companion sql");

    let bak_str = bak_path.to_str().expect("utf8 path");
    let outcome = engine.execute(
        &mut session,
        &format!("RESTORE FILELISTONLY FROM DISK = '{bak_str}'"),
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows.len(), 2);
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::String("sample_db".to_owned())
    );
    assert_eq!(
        outcome.result_sets[0].rows[0][2],
        SqlValue::String("D".to_owned())
    );
    assert_eq!(
        outcome.result_sets[0].rows[1][2],
        SqlValue::String("L".to_owned())
    );

    let outcome = engine.execute(
        &mut session,
        &format!(
            "RESTORE DATABASE restored_db FROM DISK = '{bak_str}' \
             WITH REPLACE, MOVE 'sample_db' TO '/var/opt/mssql/data/restored_db.mdf', \
             MOVE 'sample_db_Log' TO '/var/opt/mssql/data/restored_db_Log.ldf'"
        ),
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "USE restored_db; SELECT label FROM dbo.items");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("restored".to_owned())]]
    );

    fs::write(&bak_path, b"MSSQLBAK").expect("truncated backup");
    for sql in ["RESTORE FILELISTONLY", "RESTORE DATABASE other_db"] {
        let result = engine.execute(&mut session, &format!("{sql} FROM DISK = '{bak_str}'"));
        assert_eq!(result.error.map(|e| e.number), Some(51_000));
    }
    // A binary `.bak` without a companion `.sql` reports Msg 51000 cleanly.
    let raw_bak = dir.join("only_binary.bak");
    fs::write(&raw_bak, b"MSSQLBAK\x02\x00\x00\x00").expect("write raw bak");
    let raw_str = raw_bak.to_str().expect("utf8 path");
    let outcome = engine.execute(
        &mut session,
        &format!("RESTORE DATABASE other_db FROM DISK = '{raw_str}' WITH REPLACE"),
    );
    assert_eq!(outcome.error.map(|e| e.number), Some(51_000));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn metadata_and_ddl_fidelity_for_numeric_defaults_clustered_cdc_and_identity() {
    let engine = Engine::new();
    let mut session = session();

    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.items ( \
             code CHAR(1) NULL CONSTRAINT df_items_code DEFAULT ('N'), \
             n NUMERIC(9, 0) NULL, \
             d DECIMAL(9, 0) NULL \
         ); \
         INSERT INTO dbo.items (code, n, d) VALUES ('A', 1, 2), ('B', 3, 4); \
         ALTER TABLE dbo.items ADD id BIGINT IDENTITY(1, 1) NOT NULL; \
         ALTER TABLE dbo.items ADD CONSTRAINT pk_items PRIMARY KEY CLUSTERED (id);",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // Backfilled identity values on non-empty table.
    let outcome = engine.execute(&mut session, "SELECT id, code FROM dbo.items ORDER BY id");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::BigInt(1), SqlValue::String("A".to_owned())],
            vec![SqlValue::BigInt(2), SqlValue::String("B".to_owned())],
        ]
    );

    // INFORMATION_SCHEMA.COLUMNS distinguishes numeric vs decimal and formats COLUMN_DEFAULT.
    let outcome = engine.execute(
        &mut session,
        "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_DEFAULT \
         FROM INFORMATION_SCHEMA.COLUMNS \
         WHERE TABLE_NAME = 'items' AND COLUMN_NAME IN ('code', 'n', 'd') \
         ORDER BY COLUMN_NAME",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![
                SqlValue::String("code".to_owned()),
                SqlValue::String("char".to_owned()),
                SqlValue::String("('N')".to_owned()),
            ],
            vec![
                SqlValue::String("d".to_owned()),
                SqlValue::String("decimal".to_owned()),
                SqlValue::Null,
            ],
            vec![
                SqlValue::String("n".to_owned()),
                SqlValue::String("numeric".to_owned()),
                SqlValue::Null,
            ],
        ]
    );

    // Primary key reports CLUSTERED in sys.indexes.
    let outcome = engine.execute(
        &mut session,
        "SELECT type_desc FROM sys.indexes WHERE object_id = OBJECT_ID('dbo.items') AND is_primary_key = 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("CLUSTERED".to_owned())]]
    );

    // sp_cdc_enable_table updates sys.tables.is_tracked_by_cdc.
    let outcome = engine.execute(
        &mut session,
        "EXEC sys.sp_cdc_enable_table @source_schema = 'dbo', @source_name = 'items'; \
         SELECT is_tracked_by_cdc FROM sys.tables WHERE object_id = OBJECT_ID('dbo.items');",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Bit(true)]]);

    // Comparing bigint against a fractional string fails with Msg 8114 in SELECT and UPDATE.
    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.items WHERE id = '1.5'");
    assert_eq!(outcome.error.map(|e| e.number), Some(8114));
    let outcome = engine.execute(
        &mut session,
        "UPDATE dbo.items SET code = 'Z' WHERE id = 'abc'",
    );
    assert_eq!(outcome.error.map(|e| e.number), Some(8114));

    // SELECT @v = @v + ... accumulates across every matching row.
    let outcome = engine.execute(
        &mut session,
        "DECLARE @acc NVARCHAR(MAX) = N''; \
         SELECT @acc = @acc + code FROM dbo.items ORDER BY id; \
         SELECT @acc;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![SqlValue::String("AB".to_owned())]]
    );

    // OFFSET / FETCH accepts 64-bit counts (e.g. Number.MAX_SAFE_INTEGER).
    let outcome = engine.execute(
        &mut session,
        "SELECT id FROM dbo.items ORDER BY id OFFSET 0 ROWS FETCH NEXT 9007199254740991 ROWS ONLY",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows.len(), 2);

    // Multiple non-fatal RAISERROR statements in one batch emit all error messages.
    let outcome = engine.execute(
        &mut session,
        "RAISERROR('first', 16, 1); RAISERROR('second', 16, 1);",
    );
    assert_eq!(
        outcome.error.as_ref().map(|e| e.message.as_str()),
        Some("first")
    );
    assert_eq!(outcome.extra_errors.len(), 1);
    assert_eq!(outcome.extra_errors[0].message, "second");
}
