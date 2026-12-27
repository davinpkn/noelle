//! The SQL front end.
//!
//! ```text
//! batch text ──procedural──▶ statement boundaries + T-SQL control flow
//!                    │
//!                    └─ ordinary statement ──sqlparser_adapter──▶ ir
//! ```
//!
//! [`parse_batch`] is the only entry point the executor uses. `sqlparser`
//! types stay inside `sqlparser_adapter`.

mod hints;
mod nested_join;
mod procedural;
mod sequence;
mod spatial;
mod sqlparser_adapter;
pub(crate) use sqlparser_adapter::parse_expression_text;
mod text;

use crate::error::EngineError;
use crate::ir;

/// Parses one batch (which may contain `GO` separators) into the IR.
///
/// A `GO` boundary becomes [`ir::Statement::BatchSeparator`]; it is not a
/// statement, but it tells the executor to reset batch-local state.
pub fn parse_batch(source: &str) -> Result<Vec<ir::Statement>, EngineError> {
    procedural::parse_batch(&hints::strip_hints(&sequence::rewrite_next_value_for(
        &spatial::rewrite_geography_points(source),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ir::{Expr, Select, Statement};

    fn select(statement: &Statement) -> &Select {
        match statement {
            Statement::Select(query) => query.select().expect("expected a single SELECT block"),
            other => panic!("expected SELECT, found {other:?}"),
        }
    }

    #[test]
    fn parses_select_literals_with_aliases() {
        let statements = parse_batch("SELECT 1 AS one, 'two' two, @@VERSION").unwrap();
        let select = select(&statements[0]);
        assert_eq!(select.projection.len(), 3);
        assert_eq!(select.projection[0].alias.as_deref(), Some("one"));
        assert_eq!(select.projection[1].alias.as_deref(), Some("two"));
    }

    #[test]
    fn parses_cast_and_convert() {
        let statements =
            parse_batch("SELECT CAST(1 AS bigint), CONVERT(varchar(20), 42, 120)").unwrap();
        let select = select(&statements[0]);
        assert!(matches!(
            &select.projection[0].expr,
            Expr::Cast {
                data_type: noelle_types::SqlType::BigInt,
                ..
            }
        ));
        // `CONVERT` keeps its style so the renderer can honour it.
        assert!(matches!(
            &select.projection[1].expr,
            Expr::Convert {
                data_type: noelle_types::SqlType::VarChar { length: 20 },
                style: Some(120),
                ..
            }
        ));
    }

    #[test]
    fn parses_set_print_and_transactions() {
        let statements = parse_batch(
            "SET NOCOUNT ON\nDECLARE @x int = 5\nSET @x = @x + 1\nPRINT @x\nBEGIN TRAN\nCOMMIT",
        )
        .unwrap();
        assert_eq!(statements.len(), 6);
        assert!(matches!(statements[0], Statement::SetOption { .. }));
        assert!(matches!(statements[1], Statement::Declare { .. }));
        assert!(matches!(statements[2], Statement::SetVariable { .. }));
        assert!(matches!(statements[3], Statement::Print(_)));
        assert!(matches!(statements[4], Statement::BeginTransaction));
        assert!(matches!(statements[5], Statement::CommitTransaction));
    }

    #[test]
    fn go_is_a_separator_not_a_statement() {
        let statements = parse_batch("SELECT 1\nGO\nSELECT 2\nGO").unwrap();
        assert_eq!(statements.len(), 3);
        assert!(matches!(statements[1], Statement::BatchSeparator));
    }

    #[test]
    fn parses_table_variable_and_alter_table() {
        let statements =
            parse_batch("DECLARE @t TABLE (id int NOT NULL, note varchar(10), PRIMARY KEY (id))")
                .unwrap();
        let Statement::DeclareTable(table) = &statements[0] else {
            panic!("expected DECLARE @t TABLE, found {:?}", statements[0]);
        };
        assert_eq!(table.name, "t");
        assert_eq!(table.columns.len(), 2);
        assert_eq!(table.columns[0].name, "id");
        assert_eq!(table.constraints.len(), 1);
        assert!(matches!(
            table.constraints[0].kind,
            ir::TableConstraintKind::PrimaryKey { .. }
        ));

        let statements = parse_batch("ALTER TABLE #t ADD PRIMARY KEY CLUSTERED (id)").unwrap();
        let Statement::AlterTable(alter) = &statements[0] else {
            panic!("expected ALTER TABLE, found {:?}", statements[0]);
        };
        assert_eq!(alter.table, "#t");
        assert_eq!(alter.constraints.len(), 1);
        assert!(matches!(
            alter.constraints[0].kind,
            ir::TableConstraintKind::PrimaryKey { .. }
        ));
    }
}
