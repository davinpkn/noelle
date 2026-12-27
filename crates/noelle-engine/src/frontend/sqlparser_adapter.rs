//! The only module that names `sqlparser`.
//!
//! Everything the general parser produces is lowered here into [`crate::ir`].
//! T-SQL constructs that `sqlparser` parses differently from SQL Server are
//! either corrected (numeric literals, `IS NULL`, table hints) or reported as
//! Msg 51000 by name (`FOR XML`, `OUTPUT`, window frames, …).

use noelle_types::{Collation, MAX_LENGTH, SqlType, SqlValue};
use sqlparser::ast::{
    self, AssignmentTarget, BinaryOperator, CastKind, ColumnOption, CreateTableOptions, DataType,
    Distinct, DropFunction as SqlDropFunction, ExactNumberInfo, Expr as SqlExpr, FunctionArg,
    FunctionArgExpr, FunctionArguments, GroupByExpr, JoinConstraint as SqlJoinConstraint,
    JoinOperator as SqlJoinOperator, ObjectNamePart, OrderByKind, OrderBySort,
    SelectItem as SqlSelectItem, SetExpr, TableConstraint as SqlTableConstraint,
    TableFactor as SqlTableFactor, TableObject, UnaryOperator, Value,
};
use sqlparser::dialect::MsSqlDialect;
use sqlparser::parser::Parser;

use crate::error::EngineError;
use crate::ir;

use super::{sequence, spatial};

/// Parses one ordinary SQL statement (not a T-SQL procedural construct).
pub(crate) fn parse_statement_text(sql: &str, line: u32) -> Result<ir::Statement, EngineError> {
    // sqlparser accepts `CREATE UNIQUE INDEX` but not the CLUSTERED spelling
    // T-SQL uses; the storage layout does not change the semantics here.
    let normalized = if let Some(rest) = strip_create_index_clustering(sql) {
        format!("CREATE {}INDEX{}", rest.0, rest.1)
    } else {
        let upper = sql.to_ascii_uppercase();
        if upper.contains("CLUSTERED") || (upper.contains("CREATE") && upper.contains("INDEX")) {
            strip_inline_table_clauses(sql)
        } else {
            sql.to_owned()
        }
    };
    let normalized = rewrite_empty_in(&normalized);
    let normalized = if normalized.contains("+=") {
        rewrite_select_compound_assign(&normalized)
    } else {
        normalized
    };
    match parse_statements(&normalized, line) {
        Ok(statement) => Ok(statement),
        Err(error) => {
            let Some(rewritten) = crate::frontend::nested_join::rewrite(sql) else {
                return Err(named_fallback(sql, line).unwrap_or(error));
            };
            match parse_statements(&rewritten, line) {
                Ok(statement) => Ok(statement),
                // The rewrite only inserts parentheses, so a construct
                // rejection applies to the original too and names the gap
                // better than the backtracked syntax error does.
                Err(rewrite_error) if rewrite_error.number == 51_000 => Err(rewrite_error),
                Err(_) => Err(named_fallback(sql, line).unwrap_or(error)),
            }
        }
    }
}

/// Names a construct that `sqlparser` reads as the start of an expression and
/// then rejects with a bare syntax error further along.
///
/// `geography::Point(…)` is T-SQL's static method call on a CLR type;
/// `sqlparser` turns the `::` into a cast and then fails on the method call,
/// reporting a token from the enclosing query instead.
/// Splits `CREATE [UNIQUE] (NON)CLUSTERED INDEX` into the optional `UNIQUE `
/// prefix and the text after `INDEX`.
fn strip_create_index_clustering(sql: &str) -> Option<(&'static str, &str)> {
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    for (prefix, unique) in [
        ("CREATE UNIQUE NONCLUSTERED INDEX", "UNIQUE "),
        ("CREATE UNIQUE CLUSTERED INDEX", "UNIQUE "),
        ("CREATE NONCLUSTERED INDEX", ""),
        ("CREATE CLUSTERED INDEX", ""),
    ] {
        if upper.starts_with(prefix) {
            return Some((unique, &trimmed[prefix.len()..]));
        }
    }
    None
}

/// Strips `CLUSTERED` / `NONCLUSTERED` after `PRIMARY KEY` or `UNIQUE` and
/// inline column-level `INDEX <name>` clauses inside `CREATE TABLE`, which
/// `sqlparser` does not accept.
fn strip_inline_table_clauses(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut in_single = false;
    let mut depth = 0_usize;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single {
            if ch == b'(' {
                depth += 1;
            } else if ch == b')' {
                depth = depth.saturating_sub(1);
            } else if ch.is_ascii_alphabetic() {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &sql[start..i];
                if (word.eq_ignore_ascii_case("CLUSTERED")
                    || word.eq_ignore_ascii_case("NONCLUSTERED"))
                    && let Some(prev) = out.split_whitespace().last()
                    && (prev.eq_ignore_ascii_case("KEY") || prev.eq_ignore_ascii_case("UNIQUE"))
                {
                    continue;
                }
                // Inline column or table-level INDEX inside CREATE TABLE:
                // - column-level: `col TYPE [NOT NULL] INDEX ix_name`
                // - table-level:  `INDEX ix_name [UNIQUE] [CLUSTERED|NONCLUSTERED] (cols)`
                if depth == 1 && word.eq_ignore_ascii_case("INDEX") {
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let name_start = j;
                    if j < bytes.len() {
                        if bytes[j] == b'[' {
                            while j < bytes.len() && bytes[j] != b']' {
                                j += 1;
                            }
                            if j < bytes.len() {
                                j += 1;
                            }
                        } else if bytes[j] == b'"' {
                            j += 1;
                            while j < bytes.len() && bytes[j] != b'"' {
                                j += 1;
                            }
                            if j < bytes.len() {
                                j += 1;
                            }
                        } else {
                            while j < bytes.len()
                                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                            {
                                j += 1;
                            }
                        }
                        let ix_name = &sql[name_start..j];
                        let mut k = j;
                        let mut is_unique = false;
                        loop {
                            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                                k += 1;
                            }
                            let ws = k;
                            while k < bytes.len() && bytes[k].is_ascii_alphabetic() {
                                k += 1;
                            }
                            let kw = &sql[ws..k];
                            if kw.eq_ignore_ascii_case("UNIQUE") {
                                is_unique = true;
                            } else if kw.eq_ignore_ascii_case("CLUSTERED")
                                || kw.eq_ignore_ascii_case("NONCLUSTERED")
                            {
                                // ignore clustering
                            } else {
                                k = ws;
                                break;
                            }
                        }
                        if k >= bytes.len() || bytes[k] == b',' || bytes[k] == b')' {
                            // Column-level `INDEX ix_name`
                            i = k;
                            continue;
                        }
                        if bytes[k] == b'(' {
                            // Table-level `INDEX ix_name [UNIQUE] [NONCLUSTERED] (cols)`
                            if is_unique {
                                out.push_str("CONSTRAINT ");
                                out.push_str(ix_name);
                                out.push_str(" UNIQUE ");
                                i = k;
                                continue;
                            }
                            // Non-unique table-level index: skip `(...)` and any trailing comma
                            let mut paren = 0_usize;
                            while k < bytes.len() {
                                if bytes[k] == b'(' {
                                    paren += 1;
                                } else if bytes[k] == b')' {
                                    paren = paren.saturating_sub(1);
                                    if paren == 0 {
                                        k += 1;
                                        break;
                                    }
                                }
                                k += 1;
                            }
                            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                                k += 1;
                            }
                            if k < bytes.len() && bytes[k] == b',' {
                                k += 1;
                            } else {
                                // Remove a preceding comma if this was the last entry before `)`
                                let trimmed_len = out.trim_end().len();
                                if trimmed_len > 0 && out.as_bytes()[trimmed_len - 1] == b',' {
                                    out.truncate(trimmed_len - 1);
                                }
                            }
                            i = k;
                            continue;
                        }
                    }
                }
                out.push_str(word);
                continue;
            }
        }
        let ch = sql[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `IN ()` is emitted by clients building an empty filter list. SQL Server
/// rejects it; treating it as `IN (NULL)` keeps the cleanup harmless.
fn rewrite_empty_in(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut index = 0;
    while index < chars.len() {
        let is_in = index + 1 < chars.len()
            && (chars[index] == 'i' || chars[index] == 'I')
            && (chars[index + 1] == 'n' || chars[index + 1] == 'N')
            && (index == 0 || !chars[index - 1].is_alphanumeric());
        if is_in {
            let mut next = index + 2;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if next < chars.len() && chars[next] == '(' {
                let mut close = next + 1;
                while close < chars.len() && chars[close].is_whitespace() {
                    close += 1;
                }
                if close < chars.len() && chars[close] == ')' {
                    out.push_str("IN (NULL)");
                    index = close + 1;
                    continue;
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// Rewrites T-SQL compound assignment `SELECT @var += expr` into
/// `SELECT @var = @var + expr` outside string literals.
fn rewrite_select_compound_assign(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 16);
    let mut i = 0;
    let mut in_single = false;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single && bytes[i] == b'@' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let var = &sql[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if var.len() > 1 && bytes.get(j..j + 2) == Some(b"+=") {
                out.push_str(var);
                out.push_str(" = ");
                out.push_str(var);
                out.push_str(" + ");
                i = j + 2;
                continue;
            }
            out.push_str(var);
            continue;
        }
        let ch = sql[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn named_fallback(sql: &str, line: u32) -> Option<EngineError> {
    crate::frontend::nested_join::has_static_method_call(sql)
        .then(|| EngineError::unsupported("static method call on a CLR type (`::`)", line))
}

fn parse_statements(sql: &str, line: u32) -> Result<ir::Statement, EngineError> {
    let statements =
        Parser::parse_sql(&MsSqlDialect {}, sql).map_err(|error| parser_error(error, line))?;
    if statements.len() != 1 {
        return Err(EngineError::syntax(
            format!("expected one statement, found {}", statements.len()),
            line,
        ));
    }
    let statement = statements.into_iter().next().expect("length checked");
    lower_statement(&statement, line)
}

/// Parses one scalar expression.
pub(crate) fn parse_expression_text(sql: &str, line: u32) -> Result<ir::Expr, EngineError> {
    match parse_expression_once(sql, line) {
        Ok(expr) => Ok(expr),
        Err(error) => {
            // An expression can hold a subquery whose delayed-`ON` join chain
            // needs the same parenthesisation a statement gets.
            let Some(rewritten) = crate::frontend::nested_join::rewrite(sql) else {
                return Err(error);
            };
            match parse_expression_once(&rewritten, line) {
                Ok(expr) => Ok(expr),
                Err(rewrite_error) if rewrite_error.number == 51_000 => Err(rewrite_error),
                Err(_) => Err(error),
            }
        }
    }
}

fn parse_expression_once(sql: &str, line: u32) -> Result<ir::Expr, EngineError> {
    let mut parser = Parser::new(&MsSqlDialect {})
        .try_with_sql(sql)
        .map_err(|error| parser_error(error, line))?;
    let expr = parser
        .parse_expr()
        .map_err(|error| parser_error(error, line))?;
    if parser.peek_token().token != sqlparser::tokenizer::Token::EOF {
        return Err(EngineError::syntax(
            format!(
                "unexpected token {:#?} after expression {:?}",
                parser.peek_token().token,
                sql
            ),
            line,
        ));
    }
    lower_expr(&expr, line)
}

/// Parses one T-SQL data type, used by `DECLARE` and procedure parameters.
pub(crate) fn parse_data_type_text(sql: &str, line: u32) -> Result<SqlType, EngineError> {
    let mut parser = Parser::new(&MsSqlDialect {})
        .try_with_sql(sql)
        .map_err(|error| parser_error(error, line))?;
    let data_type = parser
        .parse_data_type()
        .map_err(|error| parser_error(error, line))?;
    if parser.peek_token().token != sqlparser::tokenizer::Token::EOF {
        return Err(EngineError::syntax(
            "unexpected token after data type",
            line,
        ));
    }
    lower_data_type(&data_type, line)
}

fn parser_error(error: sqlparser::parser::ParserError, line: u32) -> EngineError {
    EngineError::syntax(error.to_string(), line)
}

fn unsupported<T>(construct: impl Into<String>, line: u32) -> Result<T, EngineError> {
    Err(EngineError::unsupported(construct, line))
}

fn lower_statement(statement: &ast::Statement, line: u32) -> Result<ir::Statement, EngineError> {
    match statement {
        ast::Statement::Query(query) => lower_query_statement(query, line),
        ast::Statement::Insert(insert) => lower_insert(insert, line),
        ast::Statement::Update(update) => lower_update(update, line),
        ast::Statement::Delete(delete) => lower_delete(delete, line),
        ast::Statement::Truncate(truncate) => lower_truncate(truncate, line),
        ast::Statement::Drop {
            object_type,
            if_exists,
            names,
            cascade,
            restrict,
            purge,
            temporary,
            table,
        } => lower_drop_table(
            object_type,
            *if_exists,
            names,
            *cascade,
            *restrict,
            *purge,
            *temporary,
            table.as_ref(),
            line,
        ),
        ast::Statement::CreateTable(table) => lower_create_table(table, line),
        ast::Statement::CreateView(view) => lower_create_view(view, line),
        ast::Statement::CreateIndex(index) => lower_create_index(index, line),
        ast::Statement::AlterTable(table) => lower_alter_table(table, line),
        ast::Statement::DropProcedure {
            if_exists,
            proc_desc,
            drop_behavior,
        } => lower_drop_routine(
            ir::DropObject::Procedure,
            *if_exists,
            proc_desc,
            drop_behavior.is_some(),
            line,
        ),
        ast::Statement::DropFunction(drop) => lower_drop_function(drop, line),
        other => unsupported(statement_name(other), line),
    }
}

fn statement_name(statement: &ast::Statement) -> String {
    match statement {
        ast::Statement::CreateProcedure { .. } => "CREATE PROCEDURE".to_owned(),
        ast::Statement::CreateFunction { .. } => "CREATE FUNCTION".to_owned(),
        ast::Statement::CreateView { .. } => "CREATE VIEW".to_owned(),
        ast::Statement::CreateIndex(_) => "CREATE INDEX".to_owned(),
        ast::Statement::CreateSchema { .. } => "CREATE SCHEMA".to_owned(),
        ast::Statement::DropProcedure { .. } => "DROP PROCEDURE".to_owned(),
        ast::Statement::DropFunction(_) => "DROP FUNCTION".to_owned(),
        ast::Statement::Drop { object_type, .. } => format!("DROP {object_type}").to_uppercase(),
        _ => {
            let text = statement.to_string();
            let mut words = text.split_whitespace();
            let first = words.next().unwrap_or("statement").to_uppercase();
            if matches!(first.as_str(), "CREATE" | "ALTER" | "DROP") {
                let second = words.next().unwrap_or("statement");
                format!("{first} {}", second.to_uppercase())
            } else {
                first
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

/// Lowers a top-level query, turning the T-SQL assignment form
/// `SELECT @x = <expr> [, …]` into [`ir::Statement::SelectAssign`].
///
/// `sqlparser` reads `@x = <expr>` as an expression aliased `@x`, so the
/// assignment targets come from unquoted aliases beginning with `@`. The form
/// is only recognised at statement level.
fn lower_query_statement(query: &ast::Query, line: u32) -> Result<ir::Statement, EngineError> {
    // `WITH cte AS (…) INSERT INTO … SELECT … FROM cte`: sqlparser models the
    // whole thing as a query whose body is the insert. The CTEs belong to that
    // insert's source query.
    if let SetExpr::Insert(inner) = query.body.as_ref() {
        let ast::Statement::Insert(insert) = inner else {
            return unsupported("a CTE over a non-INSERT statement", line);
        };
        let ir::Statement::Insert(mut insert) = lower_insert(insert, line)? else {
            return unsupported("a CTE over a non-INSERT statement", line);
        };
        if let Some(with) = &query.with {
            let ctes = lower_with(with, line)?;
            if let ir::InsertSource::Query(source) = &mut insert.source {
                source.with = ctes;
            }
        }
        return Ok(ir::Statement::Insert(insert));
    }
    let targets = assignment_targets(query, line)?;
    let mut lowered = lower_query(query, line)?;
    let Some(targets) = targets else {
        return Ok(ir::Statement::Select(lowered));
    };
    if let ir::SetExpr::Select(select) = &mut lowered.body {
        for item in &mut select.projection {
            item.alias = None;
        }
    }
    Ok(ir::Statement::SelectAssign(ir::SelectAssign {
        targets,
        query: lowered,
    }))
}

/// The assignment targets when every projection item is `@var = <expr>`, or
/// `None` for an ordinary select. Mixing the two forms is rejected by name.
fn assignment_targets(query: &ast::Query, line: u32) -> Result<Option<Vec<String>>, EngineError> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Ok(None);
    };
    let mut targets = Vec::new();
    let mut assignments = 0_usize;
    for item in &select.projection {
        let ast::SelectItem::ExprWithAlias { alias, .. } = item else {
            continue;
        };
        if alias.quote_style.is_none() && alias.value.starts_with('@') {
            assignments += 1;
            targets.push(alias.value.trim_start_matches('@').to_owned());
        }
    }
    if assignments == 0 {
        return Ok(None);
    }
    if assignments != select.projection.len() {
        return Err(EngineError::unsupported(
            "SELECT combining variable assignment with data retrieval",
            line,
        ));
    }
    Ok(Some(targets))
}

fn lower_query(query: &ast::Query, line: u32) -> Result<ir::Query, EngineError> {
    let with = match &query.with {
        Some(with) => lower_with(with, line)?,
        None => Vec::new(),
    };
    let body = lower_set_expr(&query.body, line)?;
    let order_by = match &query.order_by {
        Some(order_by) => lower_order_by(order_by, line)?,
        None => Vec::new(),
    };
    let mut offset = None;
    match &query.limit_clause {
        None => {}
        // `OFFSET <n> ROWS` is T-SQL's pagination prefix; `LIMIT` is not.
        Some(ast::LimitClause::LimitOffset {
            limit: None,
            offset: Some(offset_clause),
            limit_by,
        }) if limit_by.is_empty() => {
            offset = Some(lower_expr(&offset_clause.value, line)?);
        }
        Some(_) => return unsupported("LIMIT", line),
    }
    let fetch = match &query.fetch {
        None => None,
        Some(fetch) => {
            if fetch.with_ties {
                return unsupported("FETCH … WITH TIES", line);
            }
            Some(ir::Fetch {
                quantity: fetch
                    .quantity
                    .as_ref()
                    .map(|quantity| lower_expr(quantity, line))
                    .transpose()?,
                percent: fetch.percent,
                with_ties: fetch.with_ties,
            })
        }
    };
    if !query.locks.is_empty() {
        return unsupported("locking clause", line);
    }
    let mut for_json = None;
    let for_xml = match &query.for_clause {
        None => None,
        Some(ast::ForClause::Xml {
            for_xml,
            elements,
            binary_base64,
            root,
            r#type,
        }) => {
            let ast::ForXml::Path(path) = for_xml else {
                return unsupported(format!("FOR XML {}", for_xml_mode_name(for_xml)), line);
            };
            // `ELEMENTS` only changes RAW/AUTO output; PATH ignores it, as
            // SQL Server does.
            let _ = elements;
            if *binary_base64 {
                return unsupported("FOR XML BINARY BASE64", line);
            }
            if root.is_some() {
                return unsupported("FOR XML ROOT", line);
            }
            if *r#type {
                return unsupported("FOR XML TYPE", line);
            }
            Some(ir::ForXml {
                // `FOR XML PATH` without an argument names each row element
                // `row`, which is SQL Server's default.
                path: path.clone().unwrap_or_else(|| "row".to_owned()),
            })
        }
        Some(ast::ForClause::Json {
            for_json: _,
            root,
            include_null_values,
            without_array_wrapper,
        }) => {
            for_json = Some(ir::ForJson {
                include_null_values: *include_null_values,
                without_array_wrapper: *without_array_wrapper,
                root: root.clone(),
            });
            None
        }
        Some(_) => return unsupported("FOR clause", line),
    };
    if query.settings.is_some() {
        return unsupported("SETTINGS", line);
    }
    if query.format_clause.is_some() {
        return unsupported("FORMAT", line);
    }
    if !query.pipe_operators.is_empty() {
        return unsupported("pipe operator", line);
    }
    Ok(ir::Query {
        with,
        body,
        order_by,
        offset,
        fetch,
        for_xml,
        for_json,
        hints: Vec::new(),
    })
}

fn for_xml_mode_name(for_xml: &ast::ForXml) -> &'static str {
    match for_xml {
        ast::ForXml::Raw(_) => "RAW",
        ast::ForXml::Auto => "AUTO",
        ast::ForXml::Explicit => "EXPLICIT",
        ast::ForXml::Path(_) => "PATH",
    }
}

fn set_expr_name(expr: &SetExpr) -> String {
    match expr {
        SetExpr::Select(_) => "SELECT".to_owned(),
        SetExpr::Query(_) => "parenthesised query".to_owned(),
        SetExpr::SetOperation { op, .. } => op.to_string().to_uppercase(),
        SetExpr::Values(_) => "VALUES".to_owned(),
        SetExpr::Insert(_) => "INSERT".to_owned(),
        SetExpr::Update(_) => "UPDATE".to_owned(),
        SetExpr::Delete(_) => "DELETE".to_owned(),
        SetExpr::Merge(_) => "MERGE".to_owned(),
        SetExpr::Table(_) => "TABLE".to_owned(),
    }
}

fn lower_set_expr(expr: &SetExpr, line: u32) -> Result<ir::SetExpr, EngineError> {
    match expr {
        SetExpr::Select(select) => Ok(ir::SetExpr::Select(Box::new(lower_select(select, line)?))),
        SetExpr::Query(query) => Ok(ir::SetExpr::Query(Box::new(lower_query(query, line)?))),
        SetExpr::SetOperation {
            op,
            set_quantifier,
            left,
            right,
        } => {
            let operator = match op {
                ast::SetOperator::Union => ir::SetOperator::Union,
                ast::SetOperator::Intersect => ir::SetOperator::Intersect,
                ast::SetOperator::Except => ir::SetOperator::Except,
                other => return unsupported(format!("set operator {other}"), line),
            };
            let all = match set_quantifier {
                ast::SetQuantifier::All => true,
                ast::SetQuantifier::Distinct | ast::SetQuantifier::None => false,
                other => {
                    return unsupported(format!("set quantifier {other}"), line);
                }
            };
            Ok(ir::SetExpr::SetOperation {
                op: operator,
                all,
                left: Box::new(lower_set_expr(left, line)?),
                right: Box::new(lower_set_expr(right, line)?),
            })
        }
        other => unsupported(set_expr_name(other), line),
    }
}

fn lower_with(with: &ast::With, line: u32) -> Result<Vec<ir::Cte>, EngineError> {
    if with.recursive {
        return unsupported("WITH RECURSIVE", line);
    }
    let mut ctes = Vec::with_capacity(with.cte_tables.len());
    for cte in &with.cte_tables {
        if cte.materialized.is_some() || cte.from.is_some() {
            return unsupported("CTE materialisation", line);
        }
        ctes.push(ir::Cte {
            name: cte.alias.name.value.clone(),
            columns: cte
                .alias
                .columns
                .iter()
                .map(|column| column.name.value.clone())
                .collect(),
            query: Box::new(lower_query(&cte.query, line)?),
        });
    }
    Ok(ctes)
}

fn lower_select(select: &ast::Select, line: u32) -> Result<ir::Select, EngineError> {
    if !select.optimizer_hints.is_empty() {
        return unsupported("optimizer hint", line);
    }
    if select.select_modifiers.is_some() {
        return unsupported("SELECT modifier", line);
    }
    let distinct = match &select.distinct {
        None => false,
        Some(Distinct::Distinct) => true,
        Some(Distinct::All) => false,
        Some(Distinct::On(_)) => return unsupported("DISTINCT ON", line),
    };
    let top = match &select.top {
        Some(top) => Some(ir::Top {
            quantity: match &top.quantity {
                Some(ast::TopQuantity::Expr(expr)) => lower_expr(expr, line)?,
                Some(ast::TopQuantity::Constant(value)) => ir::Expr::Literal(SqlValue::BigInt(
                    i64::try_from(*value)
                        .map_err(|_| EngineError::syntax("TOP value out of range", line))?,
                )),
                None => return Err(EngineError::syntax("TOP requires a value", line)),
            },
            percent: top.percent,
            with_ties: top.with_ties,
        }),
        None => None,
    };
    let projection = select
        .projection
        .iter()
        .map(|item| lower_select_item(item, line))
        .collect::<Result<Vec<_>, _>>()?;
    let from = select
        .from
        .iter()
        .map(|table| lower_table_with_joins(table, line))
        .collect::<Result<Vec<_>, _>>()?;
    let selection = select
        .selection
        .as_ref()
        .map(|expr| lower_expr(expr, line))
        .transpose()?;
    let group_by = match &select.group_by {
        GroupByExpr::Expressions(expressions, modifiers) => {
            if !modifiers.is_empty() {
                return unsupported("GROUP BY modifier", line);
            }
            expressions
                .iter()
                .map(|expr| lower_expr(expr, line))
                .collect::<Result<Vec<_>, _>>()?
        }
        GroupByExpr::All(_) => return unsupported("GROUP BY ALL", line),
    };
    let having = select
        .having
        .as_ref()
        .map(|expr| lower_expr(expr, line))
        .transpose()?;
    let into = match &select.into {
        Some(into) => Some(lower_into_target(into, line)?),
        None => None,
    };
    if select.exclude.is_some() {
        return unsupported("EXCLUDE", line);
    }
    if select.prewhere.is_some() {
        return unsupported("PREWHERE", line);
    }
    if !select.connect_by.is_empty() {
        return unsupported("CONNECT BY", line);
    }
    if !select.cluster_by.is_empty() {
        return unsupported("CLUSTER BY", line);
    }
    if !select.distribute_by.is_empty() {
        return unsupported("DISTRIBUTE BY", line);
    }
    if !select.sort_by.is_empty() {
        return unsupported("SORT BY", line);
    }
    if !select.named_window.is_empty() {
        return unsupported("named window", line);
    }
    if select.qualify.is_some() {
        return unsupported("QUALIFY", line);
    }
    if select.value_table_mode.is_some() {
        return unsupported("SELECT AS VALUE/STRUCT", line);
    }
    Ok(ir::Select {
        distinct,
        top,
        projection,
        from,
        selection,
        group_by,
        having,
        into,
    })
}

fn lower_into_target(into: &ast::SelectInto, line: u32) -> Result<String, EngineError> {
    if into.targets.len() != 1 {
        return unsupported("SELECT INTO with multiple targets", line);
    }
    match &into.targets[0] {
        SqlExpr::Identifier(ident) => Ok(ident.value.clone()),
        SqlExpr::CompoundIdentifier(parts) => Ok(parts
            .iter()
            .map(|part| part.value.clone())
            .collect::<Vec<_>>()
            .join(".")),
        _ => unsupported("SELECT INTO target", line),
    }
}

fn lower_select_item(item: &SqlSelectItem, line: u32) -> Result<ir::SelectItem, EngineError> {
    match item {
        SqlSelectItem::UnnamedExpr(expr) => Ok(ir::SelectItem {
            expr: lower_expr(expr, line)?,
            alias: None,
        }),
        SqlSelectItem::ExprWithAlias { expr, alias } => Ok(ir::SelectItem {
            expr: lower_expr(expr, line)?,
            alias: Some(alias.value.clone()),
        }),
        SqlSelectItem::Wildcard(_) => Ok(ir::SelectItem {
            expr: ir::Expr::Star,
            alias: None,
        }),
        SqlSelectItem::QualifiedWildcard(kind, _) => {
            let name = match kind {
                ast::SelectItemQualifiedWildcardKind::ObjectName(name) => object_name(name, line)?,
                ast::SelectItemQualifiedWildcardKind::Expr(expr) => expr.to_string(),
            };
            Ok(ir::SelectItem {
                expr: ir::Expr::QualifiedWildcard(name),
                alias: None,
            })
        }
        SqlSelectItem::ExprWithAliases { .. } => unsupported("multiple column aliases", line),
    }
}

fn lower_order_by(order_by: &ast::OrderBy, line: u32) -> Result<Vec<ir::OrderByExpr>, EngineError> {
    if order_by.interpolate.is_some() {
        return unsupported("ORDER BY INTERPOLATE", line);
    }
    match &order_by.kind {
        OrderByKind::Expressions(expressions) => expressions
            .iter()
            .map(|expr| lower_order_expr(expr, line))
            .collect(),
        OrderByKind::All(_) => unsupported("ORDER BY ALL", line),
    }
}

fn lower_order_expr(expr: &ast::OrderByExpr, line: u32) -> Result<ir::OrderByExpr, EngineError> {
    let asc = match &expr.options.sort {
        None => None,
        Some(OrderBySort::Asc) => Some(true),
        Some(OrderBySort::Desc) => Some(false),
        Some(OrderBySort::Using(_)) => return unsupported("ORDER BY USING", line),
    };
    Ok(ir::OrderByExpr {
        expr: lower_expr(&expr.expr, line)?,
        asc,
        nulls_first: expr.options.nulls_first,
    })
}

fn lower_table_with_joins(
    table: &ast::TableWithJoins,
    line: u32,
) -> Result<ir::TableWithJoins, EngineError> {
    Ok(ir::TableWithJoins {
        relation: lower_table_factor(&table.relation, line)?,
        joins: table
            .joins
            .iter()
            .map(|join| lower_join(join, line))
            .collect::<Result<Vec<_>, _>>()?,
    })
}

fn lower_join(join: &ast::Join, line: u32) -> Result<ir::Join, EngineError> {
    if join.global {
        return unsupported("GLOBAL JOIN", line);
    }
    let operator = match &join.join_operator {
        SqlJoinOperator::Join(constraint) | SqlJoinOperator::Inner(constraint) => {
            ir::JoinOperator::Inner(lower_join_constraint(constraint, line)?)
        }
        SqlJoinOperator::Left(constraint) | SqlJoinOperator::LeftOuter(constraint) => {
            ir::JoinOperator::Left(lower_join_constraint(constraint, line)?)
        }
        SqlJoinOperator::Right(constraint) | SqlJoinOperator::RightOuter(constraint) => {
            ir::JoinOperator::Right(lower_join_constraint(constraint, line)?)
        }
        SqlJoinOperator::FullOuter(constraint) => {
            ir::JoinOperator::Full(lower_join_constraint(constraint, line)?)
        }
        SqlJoinOperator::CrossJoin(_) => ir::JoinOperator::Cross,
        SqlJoinOperator::CrossApply => ir::JoinOperator::CrossApply,
        SqlJoinOperator::OuterApply => ir::JoinOperator::OuterApply,
        other => return unsupported(format!("join {}", join_operator_name(other)), line),
    };
    Ok(ir::Join {
        relation: lower_table_factor(&join.relation, line)?,
        operator,
    })
}

fn join_operator_name(operator: &SqlJoinOperator) -> &'static str {
    match operator {
        SqlJoinOperator::Semi(_) => "SEMI",
        SqlJoinOperator::LeftSemi(_) => "LEFT SEMI",
        SqlJoinOperator::RightSemi(_) => "RIGHT SEMI",
        SqlJoinOperator::Anti(_) => "ANTI",
        SqlJoinOperator::LeftAnti(_) => "LEFT ANTI",
        SqlJoinOperator::RightAnti(_) => "RIGHT ANTI",
        SqlJoinOperator::AsOf { .. } => "ASOF",
        SqlJoinOperator::StraightJoin(_) => "STRAIGHT",
        SqlJoinOperator::ArrayJoin
        | SqlJoinOperator::LeftArrayJoin
        | SqlJoinOperator::InnerArrayJoin => "ARRAY",
        _ => "operator",
    }
}

fn lower_join_constraint(
    constraint: &SqlJoinConstraint,
    line: u32,
) -> Result<ir::JoinConstraint, EngineError> {
    match constraint {
        SqlJoinConstraint::On(expr) => Ok(ir::JoinConstraint::On(lower_expr(expr, line)?)),
        SqlJoinConstraint::Using(columns) => Ok(ir::JoinConstraint::Using(
            columns
                .iter()
                .map(|name| object_name(name, line))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        SqlJoinConstraint::Natural => unsupported("NATURAL JOIN", line),
        SqlJoinConstraint::None => Ok(ir::JoinConstraint::None),
    }
}

fn lower_table_factor(
    factor: &ast::TableFactor,
    line: u32,
) -> Result<ir::TableFactor, EngineError> {
    match factor {
        SqlTableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            ..
        } => {
            if let Some(args) = args {
                let parts = object_name_parts(name, line)?;
                if parts
                    .last()
                    .is_some_and(|part| part.eq_ignore_ascii_case("string_split"))
                {
                    return lower_string_split(args, alias.as_ref(), line);
                }
                if parts
                    .last()
                    .is_some_and(|part| part.eq_ignore_ascii_case("dm_exec_sql_text"))
                {
                    return lower_dm_exec_sql_text(args, alias.as_ref(), line);
                }
                return lower_xml_nodes(name, alias.as_ref(), args, line);
            }
            Ok(ir::TableFactor::Table {
                name: object_name(name, line)?,
                alias: alias.as_ref().map(|alias| alias.name.value.clone()),
                hints: with_hints
                    .iter()
                    .map(|hint| lower_expr(hint, line).map(|expr| expr.display_name()))
                    .collect::<Result<Vec<_>, _>>()?,
            })
        }
        SqlTableFactor::Derived {
            lateral,
            subquery,
            alias,
            ..
        } => {
            if *lateral {
                return unsupported("LATERAL derived table", line);
            }
            if let SetExpr::Values(values) = subquery.body.as_ref() {
                let rows = values
                    .rows
                    .iter()
                    .map(|row| {
                        row.content
                            .iter()
                            .map(|expr| lower_expr(expr, line))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let (alias, columns) = alias_parts(alias.as_ref());
                return Ok(ir::TableFactor::Values {
                    rows,
                    alias,
                    columns,
                });
            }
            let (alias, columns) = alias_parts(alias.as_ref());
            Ok(ir::TableFactor::Derived {
                query: Box::new(lower_query(subquery, line)?),
                alias,
                columns,
            })
        }
        SqlTableFactor::NestedJoin {
            table_with_joins,
            alias,
        } => Ok(ir::TableFactor::NestedJoin {
            table: Box::new(lower_table_with_joins(table_with_joins, line)?),
            alias: alias.as_ref().map(|alias| alias.name.value.clone()),
        }),
        SqlTableFactor::OpenJsonTable {
            json_expr,
            json_path,
            columns,
            alias,
        } => {
            let path = match json_path {
                None => None,
                Some(value) => match &value.value {
                    Value::SingleQuotedString(path) | Value::DoubleQuotedString(path) => {
                        Some(path.clone())
                    }
                    _ => return unsupported("OPENJSON path", line),
                },
            };
            let columns = columns
                .iter()
                .map(|column| {
                    Ok(ir::OpenJsonColumn {
                        name: column.name.value.clone(),
                        path: column.path.clone(),
                        data_type: lower_data_type(&column.r#type, line)?,
                    })
                })
                .collect::<Result<Vec<_>, EngineError>>()?;
            let (alias, _) = alias_parts(alias.as_ref());
            Ok(ir::TableFactor::OpenJson {
                json: lower_expr(json_expr, line)?,
                path,
                columns,
                alias,
            })
        }
        SqlTableFactor::Pivot {
            table,
            aggregate_functions,
            value_column,
            value_source,
            default_on_null,
            alias,
        } => {
            if default_on_null.is_some() {
                return unsupported("PIVOT … DEFAULT ON NULL", line);
            }
            let [aggregate] = aggregate_functions.as_slice() else {
                return unsupported("PIVOT with several aggregates", line);
            };
            if aggregate.alias.is_some() {
                return unsupported("aliased PIVOT aggregate", line);
            }
            let ir::Expr::Function { name, args, .. } = lower_expr(&aggregate.expr, line)? else {
                return unsupported("PIVOT aggregate that is not a function", line);
            };
            let argument = match args.as_slice() {
                // `COUNT(*)` counts rows; there is no per-row value.
                [] | [ir::Expr::Star] => None,
                [argument] => Some(Box::new(argument.clone())),
                _ => return unsupported("PIVOT aggregate with several arguments", line),
            };
            let [value_column] = value_column.as_slice() else {
                return unsupported("PIVOT over several columns", line);
            };
            let ir::Expr::Identifier(value_column) = lower_expr(value_column, line)? else {
                return unsupported("PIVOT over a non-column expression", line);
            };
            let ast::PivotValueSource::List(list) = value_source else {
                return unsupported("a dynamic PIVOT value source", line);
            };
            let mut values = Vec::with_capacity(list.len());
            for item in list {
                // `IN ([1], [2])` names the pivot values with quoted
                // identifiers; SQL Server reads them as values of the pivot
                // column, not as column references.
                let value = match lower_expr(&item.expr, line)? {
                    ir::Expr::Literal(value) => value,
                    ir::Expr::Identifier(name) => pivot_value(&name),
                    other => {
                        return unsupported(format!("PIVOT value {}", other.display_name()), line);
                    }
                };
                let name = item
                    .alias
                    .as_ref()
                    .map_or_else(|| value.to_display_string(), |alias| alias.value.clone());
                values.push((value, name));
            }
            Ok(ir::TableFactor::Pivot {
                source: Box::new(lower_table_factor(table, line)?),
                function: name,
                argument,
                value_column,
                values,
                alias: alias.as_ref().map(|alias| alias.name.value.clone()),
            })
        }
        SqlTableFactor::Unpivot {
            table,
            value,
            name,
            columns,
            null_inclusion,
            alias,
        } => {
            let ir::Expr::Identifier(value_column) = lower_expr(value, line)? else {
                return unsupported("UNPIVOT with a non-column value expression", line);
            };
            let mut unpivot_columns = Vec::with_capacity(columns.len());
            for item in columns {
                let col_name = match lower_expr(&item.expr, line)? {
                    ir::Expr::Identifier(col) => col,
                    other => {
                        return unsupported(
                            format!("UNPIVOT column {}", other.display_name()),
                            line,
                        );
                    }
                };
                let label = item
                    .alias
                    .as_ref()
                    .map_or_else(|| col_name.clone(), |alias| alias.value.clone());
                unpivot_columns.push((col_name, label));
            }
            Ok(ir::TableFactor::Unpivot {
                source: Box::new(lower_table_factor(table, line)?),
                value_column,
                name_column: name.value.clone(),
                columns: unpivot_columns,
                include_nulls: matches!(null_inclusion, Some(ast::NullInclusion::IncludeNulls)),
                alias: alias.as_ref().map(|alias| alias.name.value.clone()),
            })
        }
        other => unsupported(table_factor_name(other), line),
    }
}

/// The value a PIVOT's `IN ([…])` list names: a number when it parses as one,
/// otherwise the identifier's text.
fn pivot_value(name: &str) -> SqlValue {
    if let Ok(value) = name.parse::<i32>() {
        return SqlValue::Int(value);
    }
    if let Ok(value) = name.parse::<i64>() {
        return SqlValue::BigInt(value);
    }
    if let Ok(value) = name.parse::<rust_decimal::Decimal>() {
        return SqlValue::Decimal(value);
    }
    SqlValue::String(name.to_owned())
}

fn alias_parts(alias: Option<&ast::TableAlias>) -> (Option<String>, Vec<String>) {
    match alias {
        None => (None, Vec::new()),
        Some(alias) => (
            Some(alias.name.value.clone()),
            alias
                .columns
                .iter()
                .map(|column| column.name.value.clone())
                .collect(),
        ),
    }
}

/// `STRING_SPLIT(value, separator) [AS alias]`.
fn lower_string_split(
    args: &ast::TableFunctionArgs,
    alias: Option<&ast::TableAlias>,
    line: u32,
) -> Result<ir::TableFactor, EngineError> {
    if args.settings.is_some() || args.args.len() != 2 {
        return unsupported("STRING_SPLIT arguments", line);
    }
    let mut expressions = Vec::new();
    for argument in &args.args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = argument else {
            return unsupported("STRING_SPLIT arguments", line);
        };
        expressions.push(lower_expr(expr, line)?);
    }
    let separator = expressions.pop().expect("two arguments");
    let value = expressions.pop().expect("two arguments");
    let (alias, columns) = alias_parts(alias);
    if !columns.is_empty() {
        return unsupported("STRING_SPLIT alias columns", line);
    }
    Ok(ir::TableFactor::StringSplit {
        value,
        separator,
        alias,
    })
}

/// `sys.dm_exec_sql_text(sql_handle) [AS alias]`: the SQL text of a running
/// request. The application polls it to observe a cancelled statement.
fn lower_dm_exec_sql_text(
    args: &ast::TableFunctionArgs,
    alias: Option<&ast::TableAlias>,
    line: u32,
) -> Result<ir::TableFactor, EngineError> {
    if args.settings.is_some() || args.args.len() != 1 {
        return unsupported("sys.dm_exec_sql_text arguments", line);
    }
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = &args.args[0] else {
        return unsupported("sys.dm_exec_sql_text arguments", line);
    };
    let (alias, columns) = alias_parts(alias);
    if !columns.is_empty() {
        return unsupported("sys.dm_exec_sql_text alias columns", line);
    }
    Ok(ir::TableFactor::DmExecSqlText {
        handle: lower_expr(expr, line)?,
        alias,
    })
}

/// `expr.nodes('/path') [AS alias(column)]`. sqlparser keeps the receiver in
/// the table name, so `CVS.nodes` arrives as a two-part object name.
fn lower_xml_nodes(
    name: &ast::ObjectName,
    alias: Option<&ast::TableAlias>,
    args: &ast::TableFunctionArgs,
    line: u32,
) -> Result<ir::TableFactor, EngineError> {
    let parts = object_name_parts(name, line)?;
    let Some((method, receiver)) = parts.split_last() else {
        return unsupported("table-valued function", line);
    };
    if !method.eq_ignore_ascii_case("nodes") || receiver.is_empty() {
        return unsupported("table-valued function", line);
    }
    if args.settings.is_some() || args.args.len() != 1 {
        return unsupported("XML nodes() arguments", line);
    }
    let path = match &args.args[0] {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(SqlExpr::Value(value))) => match &value.value {
            Value::SingleQuotedString(path) | Value::DoubleQuotedString(path) => path.clone(),
            _ => return unsupported("XML nodes() path", line),
        },
        _ => return unsupported("XML nodes() path", line),
    };
    let (alias, column) = match alias {
        None => (None, None),
        Some(alias) => {
            if alias.columns.len() > 1 {
                return unsupported("XML nodes() alias column list", line);
            }
            (
                Some(alias.name.value.clone()),
                alias
                    .columns
                    .first()
                    .map(|column| column.name.value.clone()),
            )
        }
    };
    let expr = match receiver {
        [single] if single.starts_with('@') => {
            ir::Expr::Variable(single.trim_start_matches('@').to_owned())
        }
        [single] => ir::Expr::Identifier(single.clone()),
        many => ir::Expr::CompoundIdentifier(many.to_vec()),
    };
    Ok(ir::TableFactor::XmlNodes {
        expr,
        path,
        alias,
        column,
    })
}

fn table_factor_name(factor: &SqlTableFactor) -> &'static str {
    match factor {
        SqlTableFactor::TableFunction { .. } => "table function",
        SqlTableFactor::Function { .. } => "lateral function",
        SqlTableFactor::UNNEST { .. } => "UNNEST",
        SqlTableFactor::JsonTable { .. } => "JSON_TABLE",
        SqlTableFactor::OpenJsonTable { .. } => "OPENJSON",
        SqlTableFactor::Pivot { .. } => "PIVOT",
        SqlTableFactor::Unpivot { .. } => "UNPIVOT",
        _ => "table factor",
    }
}

// ---------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------

fn lower_insert(insert: &ast::Insert, line: u32) -> Result<ir::Statement, EngineError> {
    let (output, output_into) = lower_output(insert.output.as_ref(), line)?;
    if !insert.assignments.is_empty()
        || insert.on.is_some()
        || insert.returning.is_some()
        || insert.replace_into
        || insert.overwrite
        || insert.partitioned.is_some()
        || insert.settings.is_some()
        || insert.format_clause.is_some()
        || insert.multi_table_insert_type.is_some()
        || !insert.multi_table_into_clauses.is_empty()
        || !insert.multi_table_when_clauses.is_empty()
        || insert.multi_table_else_clause.is_some()
    {
        return unsupported("INSERT extension", line);
    }
    let table = match &insert.table {
        TableObject::TableName(name) => object_name(name, line)?,
        _ => return unsupported("INSERT into table function", line),
    };
    let source = match &insert.source {
        Some(query) => match query.body.as_ref() {
            SetExpr::Values(values) => ir::InsertSource::Values(
                values
                    .rows
                    .iter()
                    .map(|row| {
                        row.content
                            .iter()
                            .map(|expr| lower_expr(expr, line))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            // `INSERT … SELECT`, a parenthesised `INSERT … ( SELECT … )`
            // and `INSERT … SELECT … UNION …` all feed the same source.
            _ => ir::InsertSource::Query(Box::new(lower_query(query, line)?)),
        },
        None => ir::InsertSource::DefaultValues,
    };
    Ok(ir::Statement::Insert(ir::Insert {
        table,
        columns: insert
            .columns
            .iter()
            .map(|name| object_name(name, line))
            .collect::<Result<Vec<_>, _>>()?,
        source,
        output,
        output_into,
    }))
}

fn lower_update(update: &ast::Update, line: u32) -> Result<ir::Statement, EngineError> {
    let (output, output_into) = lower_output(update.output.as_ref(), line)?;
    if update.returning.is_some()
        || !update.order_by.is_empty()
        || update.limit.is_some()
        || update.or.is_some()
    {
        return unsupported("UPDATE extension", line);
    }
    // `UPDATE l … FROM table l JOIN …`: the target names an alias in FROM.
    let from = match &update.from {
        None => Vec::new(),
        Some(ast::UpdateTableFromKind::AfterSet(items)) => items
            .iter()
            .map(|item| lower_table_with_joins(item, line))
            .collect::<Result<Vec<_>, _>>()?,
        Some(ast::UpdateTableFromKind::BeforeSet(_)) => {
            return unsupported("UPDATE FROM before SET", line);
        }
    };
    let table = match &update.table.relation {
        SqlTableFactor::Table { name, .. } => object_name(name, line)?,
        _ => return unsupported("UPDATE target", line),
    };
    if !update.table.joins.is_empty() {
        return unsupported("UPDATE with JOIN", line);
    }
    let mut assignments = Vec::with_capacity(update.assignments.len());
    for assignment in &update.assignments {
        let target = match &assignment.target {
            AssignmentTarget::ColumnName(name) => object_name(name, line)?,
            AssignmentTarget::Tuple(_) => return unsupported("multi-column assignment", line),
        };
        assignments.push(ir::Assignment {
            target,
            value: lower_expr(&assignment.value, line)?,
        });
    }
    if output_into.is_some() {
        return unsupported("OUTPUT INTO on UPDATE", line);
    }
    Ok(ir::Statement::Update(ir::Update {
        table,
        assignments,
        selection: update
            .selection
            .as_ref()
            .map(|expr| lower_expr(expr, line))
            .transpose()?,
        output,
        from,
        limit: None,
        with: Vec::new(),
    }))
}

fn lower_delete(delete: &ast::Delete, line: u32) -> Result<ir::Statement, EngineError> {
    let (output, output_into) = lower_output(delete.output.as_ref(), line)?;
    if output_into.is_some() {
        return unsupported("OUTPUT INTO on DELETE", line);
    }
    if !delete.tables.is_empty()
        || delete.using.is_some()
        || delete.returning.is_some()
        || !delete.order_by.is_empty()
        || delete.limit.is_some()
    {
        return unsupported("DELETE extension", line);
    }
    let tables: &[ast::TableWithJoins] = match &delete.from {
        ast::FromTable::WithFromKeyword(tables) | ast::FromTable::WithoutKeyword(tables) => tables,
    };
    if tables.len() != 1 || !tables[0].joins.is_empty() {
        return unsupported("DELETE from multiple tables", line);
    }
    let table = match &tables[0].relation {
        SqlTableFactor::Table { name, .. } => object_name(name, line)?,
        _ => return unsupported("DELETE target", line),
    };
    Ok(ir::Statement::Delete(ir::Delete {
        table,
        selection: delete
            .selection
            .as_ref()
            .map(|expr| lower_expr(expr, line))
            .transpose()?,
        output,
        limit: None,
        from: Vec::new(),
        qualifier: None,
        with: Vec::new(),
    }))
}

/// `OUTPUT INSERTED…` is accepted; `OUTPUT … INTO` and `RETURNING` stay
/// unsupported so nothing silently writes to a second table.
fn lower_output(
    output: Option<&ast::OutputClause>,
    line: u32,
) -> Result<(Vec<ir::SelectItem>, Option<String>), EngineError> {
    match output {
        None => Ok((Vec::new(), None)),
        Some(ast::OutputClause::Output {
            select_items,
            into_table,
            ..
        }) => {
            let items = select_items
                .iter()
                .map(|item| lower_select_item(item, line))
                .collect::<Result<Vec<_>, _>>()?;
            let into = match into_table.as_ref() {
                None => None,
                Some(ast::SelectInto { targets, .. }) => match targets.as_slice() {
                    [target] => Some(lower_output_into_target(target, line)?),
                    _ => return unsupported("OUTPUT INTO with several targets", line),
                },
            };
            Ok((items, into))
        }
        Some(ast::OutputClause::Returning { .. }) => unsupported("RETURNING", line),
    }
}

/// The target of `OUTPUT … INTO @table`, which is a variable or a temp table.
fn lower_output_into_target(target: &ast::Expr, line: u32) -> Result<String, EngineError> {
    match target {
        ast::Expr::Identifier(ident) => Ok(ident.value.clone()),
        ast::Expr::CompoundIdentifier(parts) => Ok(parts
            .iter()
            .map(|part| part.value.clone())
            .collect::<Vec<_>>()
            .join(".")),
        other => unsupported(format!("OUTPUT INTO {other}"), line),
    }
}

fn lower_truncate(truncate: &ast::Truncate, line: u32) -> Result<ir::Statement, EngineError> {
    if truncate.partitions.is_some()
        || truncate.identity.is_some()
        || truncate.cascade.is_some()
        || truncate.on_cluster.is_some()
    {
        return unsupported("TRUNCATE extension", line);
    }
    if truncate.table_names.len() != 1 {
        return unsupported("TRUNCATE of multiple tables", line);
    }
    if truncate.table_names[0].only || truncate.table_names[0].has_asterisk {
        return unsupported("TRUNCATE relation modifier", line);
    }
    Ok(ir::Statement::Truncate(ir::Truncate {
        table: object_name(&truncate.table_names[0].name, line)?,
    }))
}

#[allow(clippy::too_many_arguments)]
fn lower_drop_table(
    object_type: &ast::ObjectType,
    if_exists: bool,
    names: &[ast::ObjectName],
    cascade: bool,
    restrict: bool,
    purge: bool,
    temporary: bool,
    table: Option<&ast::ObjectName>,
    line: u32,
) -> Result<ir::Statement, EngineError> {
    if cascade || restrict || purge || temporary {
        return unsupported("DROP option", line);
    }
    if *object_type == ast::ObjectType::Index {
        if names.len() != 1 {
            return unsupported("DROP INDEX of multiple indexes", line);
        }
        let Some(table) = table else {
            return Err(EngineError::syntax("DROP INDEX requires ON <table>", line));
        };
        return Ok(ir::Statement::DropIndex(ir::DropIndex {
            name: object_name(&names[0], line)?,
            table: object_name(table, line)?,
            if_exists,
        }));
    }
    if table.is_some() {
        return unsupported("DROP option", line);
    }
    match object_type {
        ast::ObjectType::Table => {
            if names.len() != 1 {
                return unsupported("DROP of multiple tables", line);
            }
            Ok(ir::Statement::DropTable {
                name: object_name(&names[0], line)?,
                if_exists,
            })
        }
        ast::ObjectType::View => Ok(ir::Statement::Drop(ir::Drop {
            object: ir::DropObject::View,
            if_exists,
            names: names
                .iter()
                .map(|name| object_name(name, line))
                .collect::<Result<Vec<_>, _>>()?,
        })),
        ast::ObjectType::Sequence => Ok(ir::Statement::Drop(ir::Drop {
            object: ir::DropObject::Sequence,
            if_exists,
            names: names
                .iter()
                .map(|name| object_name(name, line))
                .collect::<Result<Vec<_>, _>>()?,
        })),
        other => unsupported(format!("DROP {other}"), line),
    }
}

// ---------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------

fn lower_create_table(table: &ast::CreateTable, line: u32) -> Result<ir::Statement, EngineError> {
    if table.query.is_some() || table.like.is_some() || table.clone.is_some() {
        return unsupported("CREATE TABLE AS", line);
    }
    let columns = table
        .columns
        .iter()
        .map(|column| lower_column(column, line))
        .collect::<Result<Vec<_>, _>>()?;
    let constraints = table
        .constraints
        .iter()
        .map(|constraint| lower_table_constraint(constraint, line))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ir::Statement::CreateTable(ir::CreateTable {
        name: object_name(&table.name, line)?,
        temporary: table.temporary,
        columns,
        constraints,
    }))
}

/// Parses the parenthesised column list of `DECLARE @t TABLE (…)`.
///
/// The list is the same one `CREATE TABLE` accepts, so it goes through the
/// `CREATE TABLE` lowering rather than a second column parser.
pub(crate) fn parse_table_definition(
    name: &str,
    definition: &str,
    line: u32,
) -> Result<(Vec<ir::ColumnDefinition>, Vec<ir::TableConstraint>), EngineError> {
    let definition = strip_inline_indexes(definition);
    let text = format!("CREATE TABLE @{name} {definition}");
    let statement = parse_statement_text(&text, line)?;
    match statement {
        ir::Statement::CreateTable(create) => Ok((create.columns, create.constraints)),
        _ => Err(EngineError::syntax(
            "DECLARE @t TABLE requires a column list",
            line,
        )),
    }
}

/// Removes T-SQL inline index clauses from a table definition:
/// `INDEX ix (a, b)`, `UNIQUE NONCLUSTERED INDEX ix (a)`, with their
/// `WITH (...)`/`WHERE ...` tail. `DECLARE @t TABLE` accepts them, but they
/// only describe storage; the engine keeps no index for a table variable.
fn strip_inline_indexes(definition: &str) -> String {
    let trimmed = definition.trim();
    let Some(inner) = trimmed
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return definition.to_owned();
    };
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut chars = inner.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if let Some(opening) = quote {
            if character == opening {
                if chars.peek().is_some_and(|(_, next)| *next == opening) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match character {
            '\'' | '"' | '[' => quote = Some(if character == '[' { ']' } else { character }),
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                items.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    items.push(&inner[start..]);
    let is_inline_index = |item: &str| {
        let words: Vec<String> = item
            .split_whitespace()
            .take(3)
            .map(|word| word.to_ascii_uppercase())
            .collect();
        let modifier = |word: &str| matches!(word, "UNIQUE" | "CLUSTERED" | "NONCLUSTERED");
        match words.as_slice() {
            [first, ..] if first == "INDEX" => true,
            [first, second, ..] if modifier(first) && second == "INDEX" => true,
            [first, second, third] if modifier(first) && modifier(second) && third == "INDEX" => {
                true
            }
            _ => false,
        }
    };
    let kept: Vec<&str> = items
        .into_iter()
        .filter(|item| !is_inline_index(item.trim()))
        .collect();
    format!("({})", kept.join(","))
}

fn lower_create_view(view: &ast::CreateView, line: u32) -> Result<ir::Statement, EngineError> {
    if view.materialized || view.secure || view.temporary || view.if_not_exists {
        return unsupported("CREATE VIEW modifier", line);
    }
    if view.to.is_some() || view.comment.is_some() || !view.cluster_by.is_empty() {
        return unsupported("CREATE VIEW option", line);
    }
    if view.params.is_some() || view.with_no_schema_binding || view.copy_grants {
        return unsupported("CREATE VIEW option", line);
    }
    if !matches!(view.options, CreateTableOptions::None) {
        return unsupported("CREATE VIEW option", line);
    }
    let mut columns = Vec::with_capacity(view.columns.len());
    for column in &view.columns {
        if column.data_type.is_some() || column.options.is_some() {
            return unsupported("typed CREATE VIEW column", line);
        }
        columns.push(column.name.value.clone());
    }
    Ok(ir::Statement::CreateView(ir::CreateView {
        name: object_name(&view.name, line)?,
        columns,
        query: lower_query(&view.query, line)?,
        or_alter: view.or_alter || view.or_replace,
    }))
}

fn lower_create_index(index: &ast::CreateIndex, line: u32) -> Result<ir::Statement, EngineError> {
    if index.concurrently
        || index.r#async
        || index.if_not_exists
        || index.using.is_some()
        || index.nulls_distinct.is_some()
        || !index.with.is_empty()
        || !index.alter_options.is_empty()
    {
        return unsupported("CREATE INDEX option", line);
    }
    let Some(name) = &index.name else {
        return Err(EngineError::syntax("CREATE INDEX requires a name", line));
    };
    Ok(ir::Statement::CreateIndex(ir::CreateIndex {
        name: object_name(name, line)?,
        table: object_name(&index.table_name, line)?,
        columns: index_columns(&index.columns, line)?,
        include: index
            .include
            .iter()
            .map(|ident| ident.value.clone())
            .collect(),
        unique: index.unique,
        filter: index
            .predicate
            .as_ref()
            .map(|predicate| lower_expr(predicate, line))
            .transpose()?,
    }))
}

/// `ALTER TABLE <table> ADD <constraint>[, …]`.
///
/// A table variable cannot be altered at all in T-SQL; that is rejected here.
/// Only key constraints are lowered, because they are the only addition the
/// engine enforces.
fn lower_alter_table(table: &ast::AlterTable, line: u32) -> Result<ir::Statement, EngineError> {
    if table.if_exists || table.only || table.on_cluster.is_some() || table.table_type.is_some() {
        return unsupported("ALTER TABLE option", line);
    }
    let name = object_name(&table.name, line)?;
    if crate::executor::is_table_variable(&name) {
        // A table variable cannot be altered: T-SQL rejects the statement at
        // parse time, before any scope is consulted.
        return Err(EngineError::syntax_near(&name, line));
    }
    let mut columns = Vec::with_capacity(table.operations.len());
    let mut constraints = Vec::with_capacity(table.operations.len());
    let defaults = Vec::new();
    let mut drops = Vec::new();
    for operation in &table.operations {
        match operation {
            ast::AlterTableOperation::AddColumn {
                column_def,
                if_not_exists,
                column_position,
                ..
            } => {
                if *if_not_exists {
                    return unsupported("ALTER TABLE ADD COLUMN IF NOT EXISTS", line);
                }
                if column_position.is_some() {
                    return unsupported("ALTER TABLE ADD COLUMN FIRST/AFTER", line);
                }
                columns.push(lower_column(column_def, line)?);
            }
            ast::AlterTableOperation::AddConstraint {
                constraint,
                not_valid: false,
            } => {
                let constraint = lower_table_constraint(constraint, line)?;
                if !matches!(
                    constraint.kind,
                    ir::TableConstraintKind::PrimaryKey { .. }
                        | ir::TableConstraintKind::Unique { .. }
                        | ir::TableConstraintKind::ForeignKey(_)
                        | ir::TableConstraintKind::Check(_)
                ) {
                    return unsupported(
                        "ALTER TABLE ADD constraint other than PRIMARY KEY, UNIQUE, FOREIGN KEY or CHECK",
                        line,
                    );
                }
                constraints.push(constraint);
            }
            ast::AlterTableOperation::AddConstraint {
                not_valid: true, ..
            } => return unsupported("ALTER TABLE ADD CONSTRAINT NOT VALID", line),
            ast::AlterTableOperation::DropConstraint {
                name,
                drop_behavior,
                ..
            } => {
                if drop_behavior.is_some() {
                    return unsupported("ALTER TABLE DROP CONSTRAINT CASCADE/RESTRICT", line);
                }
                drops.push(ir::AlterTableDrop::Constraint(name.value.clone()));
            }
            ast::AlterTableOperation::DropColumn {
                column_names,
                if_exists,
                drop_behavior,
                ..
            } => {
                if drop_behavior.is_some() {
                    return unsupported("ALTER TABLE DROP COLUMN CASCADE/RESTRICT", line);
                }
                drops.extend(column_names.iter().map(|name| ir::AlterTableDrop::Column {
                    name: name.value.clone(),
                    if_exists: *if_exists,
                }));
            }
            other => return unsupported(format!("ALTER TABLE {other}"), line),
        }
    }
    Ok(ir::Statement::AlterTable(ir::AlterTable {
        table: name,
        columns,
        alter_columns: Vec::new(),
        constraints,
        defaults,
        drops,
        with_check: true,
    }))
}

fn lower_drop_routine(
    object: ir::DropObject,
    if_exists: bool,
    descriptions: &[ast::FunctionDesc],
    has_behavior: bool,
    line: u32,
) -> Result<ir::Statement, EngineError> {
    if has_behavior {
        return unsupported("DROP CASCADE/RESTRICT", line);
    }
    let mut names = Vec::with_capacity(descriptions.len());
    for description in descriptions {
        if description.args.is_some() {
            return unsupported("DROP routine with a parameter list", line);
        }
        names.push(object_name(&description.name, line)?);
    }
    Ok(ir::Statement::Drop(ir::Drop {
        object,
        if_exists,
        names,
    }))
}

fn lower_drop_function(drop: &SqlDropFunction, line: u32) -> Result<ir::Statement, EngineError> {
    lower_drop_routine(
        ir::DropObject::Function,
        drop.if_exists,
        &drop.func_desc,
        drop.drop_behavior.is_some(),
        line,
    )
}

fn is_numeric_data_type(data_type: &DataType) -> bool {
    match data_type {
        DataType::Numeric(_) => true,
        DataType::Custom(name, _) => name
            .0
            .last()
            .and_then(|part| part.as_ident())
            .is_some_and(|ident| ident.value.eq_ignore_ascii_case("NUMERIC")),
        _ => false,
    }
}

fn lower_column(column: &ast::ColumnDef, line: u32) -> Result<ir::ColumnDefinition, EngineError> {
    let mut definition = ir::ColumnDefinition {
        name: column.name.value.clone(),
        declared_numeric: matches!(column.data_type, DataType::Numeric(_)),
        data_type: lower_data_type(&column.data_type, line)?,
        is_numeric: is_numeric_data_type(&column.data_type),
        nullable: None,
        identity: None,
        default: None,
        default_constraint: None,
        primary_key: false,
        primary_key_name: None,
        unique: false,
        unique_name: None,
        references: None,
        checks: Vec::new(),
    };
    for option in &column.options {
        let constraint_name = option.name.as_ref().map(|name| name.value.clone());
        match &option.option {
            ColumnOption::Null => definition.nullable = Some(true),
            ColumnOption::NotNull => definition.nullable = Some(false),
            ColumnOption::Default(expr) => {
                definition.default = Some(lower_expr(expr, line)?);
                definition.default_constraint = constraint_name;
            }
            ColumnOption::PrimaryKey(_) => {
                definition.primary_key = true;
                definition.primary_key_name = constraint_name;
            }
            ColumnOption::Unique(_) => {
                definition.unique = true;
                definition.unique_name = constraint_name;
            }
            ColumnOption::Identity(identity) => {
                definition.identity = Some(lower_identity(identity, line)?);
            }
            ColumnOption::ForeignKey(foreign_key) => {
                definition.references = Some(ir::ForeignKeyReference {
                    columns: vec![definition.name.clone()],
                    table: object_name(&foreign_key.foreign_table, line)?,
                    referenced_columns: foreign_key
                        .referred_columns
                        .iter()
                        .map(|ident| ident.value.clone())
                        .collect(),
                    on_delete_cascade: matches!(
                        foreign_key.on_delete,
                        Some(ast::ReferentialAction::Cascade)
                    ),
                    on_update_cascade: matches!(
                        foreign_key.on_update,
                        Some(ast::ReferentialAction::Cascade)
                    ),
                });
            }
            ColumnOption::Check(check) => {
                let name = constraint_name
                    .or_else(|| check.name.as_ref().map(|ident| ident.value.clone()));
                definition
                    .checks
                    .push((name, lower_expr(&check.expr, line)?));
            }
            // noelle compares and sorts under the database collation, which
            // is what `DATABASE_DEFAULT` names. A different column collation
            // is not modelled; `docs/COMPATIBILITY.md` records that.
            ColumnOption::Collation(_) => {}
            other => return unsupported(column_option_name(other), line),
        }
    }
    Ok(definition)
}

fn lower_identity(
    identity: &ast::IdentityPropertyKind,
    line: u32,
) -> Result<ir::Identity, EngineError> {
    let property = match identity {
        ast::IdentityPropertyKind::Identity(property)
        | ast::IdentityPropertyKind::Autoincrement(property) => property,
    };
    let Some(parameters) = &property.parameters else {
        return Ok(ir::Identity {
            seed: 1,
            increment: 1,
        });
    };
    let parameters = match parameters {
        ast::IdentityPropertyFormatKind::FunctionCall(parameters)
        | ast::IdentityPropertyFormatKind::StartAndIncrement(parameters) => parameters,
    };
    Ok(ir::Identity {
        seed: int_literal(&parameters.seed, line)?,
        increment: int_literal(&parameters.increment, line)?,
    })
}

fn int_literal(expr: &SqlExpr, line: u32) -> Result<i64, EngineError> {
    match expr {
        SqlExpr::Value(value) => match &value.value {
            Value::Number(number, _) => number
                .parse::<i64>()
                .map_err(|_| EngineError::syntax("numeric value out of range", line)),
            _ => Err(EngineError::syntax("expected an integer literal", line)),
        },
        SqlExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => Ok(-int_literal(expr, line)?),
        _ => Err(EngineError::syntax("expected an integer literal", line)),
    }
}

fn column_option_name(option: &ColumnOption) -> &'static str {
    match option {
        ColumnOption::Materialized(_) => "column MATERIALIZED",
        ColumnOption::Ephemeral(_) => "column EPHEMERAL",
        ColumnOption::Alias(_) => "column ALIAS",
        ColumnOption::Check(_) => "column CHECK",
        ColumnOption::DialectSpecific(_) => "column dialect option",
        ColumnOption::CharacterSet(_) => "column CHARACTER SET",
        ColumnOption::Collation(_) => "column COLLATE",
        ColumnOption::Comment(_) => "column COMMENT",
        ColumnOption::OnUpdate(_) => "column ON UPDATE",
        ColumnOption::Generated { .. } => "generated column",
        ColumnOption::Options(_) => "column OPTIONS",
        ColumnOption::OnConflict(_) => "column ON CONFLICT",
        _ => "column option",
    }
}

fn lower_table_constraint(
    constraint: &SqlTableConstraint,
    line: u32,
) -> Result<ir::TableConstraint, EngineError> {
    match constraint {
        SqlTableConstraint::PrimaryKey(primary) => Ok(ir::TableConstraint {
            name: primary.name.as_ref().map(|ident| ident.value.clone()),
            kind: ir::TableConstraintKind::PrimaryKey {
                columns: index_columns(&primary.columns, line)?,
            },
        }),
        SqlTableConstraint::Unique(unique) => Ok(ir::TableConstraint {
            name: unique.name.as_ref().map(|ident| ident.value.clone()),
            kind: ir::TableConstraintKind::Unique {
                columns: index_columns(&unique.columns, line)?,
            },
        }),
        SqlTableConstraint::ForeignKey(foreign) => Ok(ir::TableConstraint {
            name: foreign.name.as_ref().map(|ident| ident.value.clone()),
            kind: ir::TableConstraintKind::ForeignKey(ir::ForeignKeyReference {
                columns: foreign
                    .columns
                    .iter()
                    .map(|ident| ident.value.clone())
                    .collect(),
                table: object_name(&foreign.foreign_table, line)?,
                referenced_columns: foreign
                    .referred_columns
                    .iter()
                    .map(|ident| ident.value.clone())
                    .collect(),
                on_delete_cascade: matches!(
                    foreign.on_delete,
                    Some(ast::ReferentialAction::Cascade)
                ),
                on_update_cascade: matches!(
                    foreign.on_update,
                    Some(ast::ReferentialAction::Cascade)
                ),
            }),
        }),
        SqlTableConstraint::Check(check) => Ok(ir::TableConstraint {
            name: check.name.as_ref().map(|ident| ident.value.clone()),
            kind: ir::TableConstraintKind::Check(lower_expr(&check.expr, line)?),
        }),
        other => unsupported(format!("table constraint {}", other), line),
    }
}

fn index_columns(columns: &[ast::IndexColumn], line: u32) -> Result<Vec<String>, EngineError> {
    columns
        .iter()
        .map(|column| match &column.column.expr {
            SqlExpr::Identifier(ident) => Ok(ident.value.clone()),
            _ => unsupported("index expression", line),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

fn lower_expr(expr: &SqlExpr, line: u32) -> Result<ir::Expr, EngineError> {
    match expr {
        SqlExpr::Value(value) => match &value.value {
            Value::Placeholder(text) if text.eq_ignore_ascii_case("$action") => {
                Ok(ir::Expr::Identifier("$action".to_owned()))
            }
            other => Ok(ir::Expr::Literal(lower_value(other, line)?)),
        },
        SqlExpr::Identifier(ident) => Ok(lower_ident(&ident.value)),
        SqlExpr::CompoundIdentifier(parts) => Ok(ir::Expr::CompoundIdentifier(
            parts.iter().map(|part| part.value.clone()).collect(),
        )),
        SqlExpr::Nested(expr) => lower_expr(expr, line),
        SqlExpr::UnaryOp { op, expr } => match op {
            UnaryOperator::Minus => Ok(ir::Expr::Unary {
                op: ir::UnaryOp::Negate,
                expr: Box::new(lower_expr(expr, line)?),
            }),
            UnaryOperator::Not => Ok(ir::Expr::Unary {
                op: ir::UnaryOp::Not,
                expr: Box::new(lower_expr(expr, line)?),
            }),
            UnaryOperator::Plus => lower_expr(expr, line),
            other => unsupported(format!("unary operator {other}"), line),
        },
        SqlExpr::BinaryOp { left, op, right } => Ok(ir::Expr::Binary {
            op: lower_binary_operator(op, line)?,
            left: Box::new(lower_expr(left, line)?),
            right: Box::new(lower_expr(right, line)?),
        }),
        SqlExpr::Trim {
            trim_where,
            trim_what,
            expr,
            trim_characters,
        } => {
            if trim_what.is_some() || trim_characters.is_some() {
                return unsupported("TRIM character set", line);
            }
            let name = match trim_where {
                None | Some(ast::TrimWhereField::Both) => "TRIM",
                Some(ast::TrimWhereField::Leading) => "LTRIM",
                Some(ast::TrimWhereField::Trailing) => "RTRIM",
            };
            Ok(ir::Expr::Function {
                name: name.to_owned(),
                args: vec![lower_expr(expr, line)?],
                distinct: false,
                over: None,
                within_group: Vec::new(),
            })
        }
        // `sqlparser` gives `FLOOR`/`CEILING` their own nodes; T-SQL has no
        // `TO <field>` form, so they are ordinary functions here.
        SqlExpr::Floor { expr, .. } => Ok(ir::Expr::Function {
            name: "FLOOR".to_owned(),
            args: vec![lower_expr(expr, line)?],
            distinct: false,
            over: None,
            within_group: Vec::new(),
        }),
        SqlExpr::Ceil { expr, .. } => Ok(ir::Expr::Function {
            name: "CEILING".to_owned(),
            args: vec![lower_expr(expr, line)?],
            distinct: false,
            over: None,
            within_group: Vec::new(),
        }),
        SqlExpr::Function(function) => lower_function(function, line),
        SqlExpr::Cast {
            kind,
            expr,
            data_type,
            ..
        } => {
            let data_type = lower_cast_data_type(data_type, line)?;
            match kind {
                CastKind::Cast => Ok(ir::Expr::Cast {
                    expr: Box::new(lower_expr(expr, line)?),
                    data_type,
                }),
                // `TRY_CAST` yields NULL instead of raising 245.
                CastKind::TryCast => Ok(ir::Expr::TryCast {
                    expr: Box::new(lower_expr(expr, line)?),
                    data_type,
                }),
                CastKind::SafeCast => unsupported("SAFE_CAST", line),
                CastKind::DoubleColon => unsupported("the :: cast operator", line),
            }
        }
        SqlExpr::Collate { expr, collation } => {
            let name = object_name(collation, line)?;
            // `DATABASE_DEFAULT` names the database collation, which is the
            // engine's default.
            let collation = if name.eq_ignore_ascii_case("DATABASE_DEFAULT") {
                Collation::DEFAULT
            } else {
                Collation::parse(&name)
                    .ok_or_else(|| EngineError::unsupported(format!("COLLATE {name}"), line))?
            };
            Ok(ir::Expr::Collate {
                expr: Box::new(lower_expr(expr, line)?),
                collation,
            })
        }
        SqlExpr::CompoundFieldAccess { root, access_chain } => {
            if let [ast::AccessExpr::Dot(SqlExpr::Function(function))] = access_chain.as_slice() {
                let parts = object_name_parts(&function.name, line)?;
                if let [method] = parts.as_slice()
                    && let Some(method) = xml_method_name(method)
                {
                    return lower_xml_method_call(lower_expr(root, line)?, method, function, line);
                }
            }
            lower_field_access(root, access_chain, line)
        }
        SqlExpr::Convert {
            is_try,
            expr,
            data_type,
            styles,
            ..
        } => {
            if *is_try {
                return unsupported("TRY_CONVERT", line);
            }
            let Some(data_type) = data_type else {
                return unsupported("CONVERT without a type", line);
            };
            // A non-literal style (`CONVERT(varchar(10), x, @style)`) still
            // converts; only the rendering style is lost, which is documented.
            let style = match styles.as_slice() {
                [] => None,
                [style] => match style {
                    SqlExpr::Value(value) => match &value.value {
                        Value::Number(number, _) => Some(
                            number
                                .parse::<i32>()
                                .map_err(|_| EngineError::syntax("style out of range", line))?,
                        ),
                        _ => None,
                    },
                    _ => None,
                },
                _ => return unsupported("CONVERT with several styles", line),
            };
            Ok(ir::Expr::Convert {
                expr: Box::new(lower_expr(expr, line)?),
                data_type: lower_cast_data_type(data_type, line)?,
                style,
            })
        }
        SqlExpr::IsNull(expr) => Ok(ir::Expr::IsNull {
            expr: Box::new(lower_expr(expr, line)?),
            negated: false,
        }),
        SqlExpr::IsNotNull(expr) => Ok(ir::Expr::IsNull {
            expr: Box::new(lower_expr(expr, line)?),
            negated: true,
        }),
        SqlExpr::Between {
            expr,
            negated,
            low,
            high,
        } => Ok(ir::Expr::Between {
            expr: Box::new(lower_expr(expr, line)?),
            negated: *negated,
            low: Box::new(lower_expr(low, line)?),
            high: Box::new(lower_expr(high, line)?),
        }),
        SqlExpr::InList {
            expr,
            list,
            negated,
        } => Ok(ir::Expr::InList {
            expr: Box::new(lower_expr(expr, line)?),
            list: list
                .iter()
                .map(|item| lower_expr(item, line))
                .collect::<Result<Vec<_>, _>>()?,
            negated: *negated,
        }),
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => Ok(ir::Expr::InSubquery {
            expr: Box::new(lower_expr(expr, line)?),
            subquery: Box::new(lower_query(subquery, line)?),
            negated: *negated,
        }),
        SqlExpr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            // `sqlparser` has a dedicated node for SUBSTRING's SQL-standard
            // syntax; SQL Server accepts both that and the comma form, so both
            // lower to the ordinary function call the executor knows.
            let mut args = vec![lower_expr(expr, line)?];
            if let Some(start) = substring_from {
                args.push(lower_expr(start, line)?);
            }
            if let Some(length) = substring_for {
                args.push(lower_expr(length, line)?);
            }
            Ok(ir::Expr::Function {
                name: "SUBSTRING".to_owned(),
                args,
                distinct: false,
                over: None,
                within_group: Vec::new(),
            })
        }
        SqlExpr::Like {
            negated,
            expr,
            pattern,
            escape_char,
            ..
        } => {
            if escape_char.is_some() {
                return unsupported("LIKE ESCAPE", line);
            }
            Ok(ir::Expr::Like {
                expr: Box::new(lower_expr(expr, line)?),
                pattern: Box::new(lower_expr(pattern, line)?),
                negated: *negated,
            })
        }
        SqlExpr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => Ok(ir::Expr::Case {
            operand: operand
                .as_ref()
                .map(|operand| lower_expr(operand, line).map(Box::new))
                .transpose()?,
            conditions: conditions
                .iter()
                .map(|condition| {
                    Ok((
                        lower_expr(&condition.condition, line)?,
                        lower_expr(&condition.result, line)?,
                    ))
                })
                .collect::<Result<Vec<_>, EngineError>>()?,
            else_result: else_result
                .as_ref()
                .map(|result| lower_expr(result, line).map(Box::new))
                .transpose()?,
        }),
        SqlExpr::Exists { subquery, negated } => Ok(ir::Expr::Exists {
            subquery: Box::new(lower_query(subquery, line)?),
            negated: *negated,
        }),
        SqlExpr::Subquery(query) => Ok(ir::Expr::Subquery(Box::new(lower_query(query, line)?))),
        SqlExpr::Wildcard(_) => Ok(ir::Expr::Star),
        SqlExpr::QualifiedWildcard(name, _) => {
            Ok(ir::Expr::QualifiedWildcard(object_name(name, line)?))
        }
        other => unsupported(expr_name(other), line),
    }
}

fn lower_ident(value: &str) -> ir::Expr {
    if let Some(name) = value.strip_prefix("@@") {
        ir::Expr::Global(name.to_owned())
    } else if let Some(name) = value.strip_prefix('@') {
        ir::Expr::Variable(name.to_owned())
    } else {
        ir::Expr::Identifier(value.to_owned())
    }
}

fn expr_name(expr: &SqlExpr) -> String {
    match expr {
        SqlExpr::Collate { .. } => "COLLATE".to_owned(),
        SqlExpr::AtTimeZone { .. } => "AT TIME ZONE".to_owned(),
        SqlExpr::InSubquery { .. } => "IN (subquery)".to_owned(),
        SqlExpr::AnyOp { .. } => "ANY".to_owned(),
        SqlExpr::AllOp { .. } => "ALL".to_owned(),
        SqlExpr::Tuple(_) => "row value".to_owned(),
        SqlExpr::JsonAccess { .. } | SqlExpr::CompoundFieldAccess { .. } => {
            "JSON access".to_owned()
        }
        other => other
            .to_string()
            .split_whitespace()
            .next()
            .unwrap_or("expression")
            .to_uppercase(),
    }
}

fn lower_binary_operator(op: &BinaryOperator, line: u32) -> Result<ir::BinaryOp, EngineError> {
    Ok(match op {
        BinaryOperator::Plus => ir::BinaryOp::Add,
        BinaryOperator::Minus => ir::BinaryOp::Subtract,
        BinaryOperator::Multiply => ir::BinaryOp::Multiply,
        BinaryOperator::Divide => ir::BinaryOp::Divide,
        BinaryOperator::Modulo => ir::BinaryOp::Modulo,
        BinaryOperator::Gt => ir::BinaryOp::Greater,
        BinaryOperator::Lt => ir::BinaryOp::Less,
        BinaryOperator::GtEq => ir::BinaryOp::GreaterOrEqual,
        BinaryOperator::LtEq => ir::BinaryOp::LessOrEqual,
        BinaryOperator::Eq => ir::BinaryOp::Equal,
        BinaryOperator::NotEq => ir::BinaryOp::NotEqual,
        BinaryOperator::And => ir::BinaryOp::And,
        BinaryOperator::Or => ir::BinaryOp::Or,
        other => return unsupported(format!("operator {other}"), line),
    })
}

fn lower_function(function: &ast::Function, line: u32) -> Result<ir::Expr, EngineError> {
    let name = object_name(&function.name, line)?;
    if name.eq_ignore_ascii_case("IDENTITY") {
        let FunctionArguments::List(list) = &function.args else {
            return unsupported("IDENTITY arguments", line);
        };
        let mut numeric = Vec::new();
        for argument in &list.args {
            let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = argument else {
                continue;
            };
            if let ast::Expr::Value(value) = expr
                && let Value::Number(number, _) = &value.value
            {
                numeric.push(number.parse::<i64>().unwrap_or(0));
            }
        }
        if numeric.len() >= 2 {
            return Ok(ir::Expr::Identity {
                seed: numeric[numeric.len() - 2],
                increment: numeric[numeric.len() - 1],
            });
        }
        return Ok(ir::Expr::Identity {
            seed: 1,
            increment: 1,
        });
    }
    if let Some((receiver, method)) = split_xml_method(&function.name, line)? {
        return lower_xml_method_call(compound_expr(receiver), method, function, line);
    }
    let name = object_name(&function.name, line)?;
    let (args, distinct) = lower_function_call_arguments(function, &name, line)?;
    let over = match &function.over {
        None => None,
        Some(ast::WindowType::WindowSpec(spec)) => {
            if spec.window_name.is_some() {
                return unsupported("named window", line);
            }
            let frame = spec
                .window_frame
                .as_ref()
                .map(|frame| lower_window_frame(frame, line))
                .transpose()?;
            Some(ir::WindowSpec {
                partition_by: spec
                    .partition_by
                    .iter()
                    .map(|expr| lower_expr(expr, line))
                    .collect::<Result<Vec<_>, _>>()?,
                order_by: spec
                    .order_by
                    .iter()
                    .map(|expr| lower_order_expr(expr, line))
                    .collect::<Result<Vec<_>, _>>()?,
                frame,
            })
        }
        Some(ast::WindowType::NamedWindow(_)) => return unsupported("named window", line),
    };
    if over.is_none() {
        if name.eq_ignore_ascii_case(spatial::POINT_FUNCTION) {
            return lower_geography_point(args, line);
        }
        if name.eq_ignore_ascii_case(sequence::NEXT_VALUE_FUNCTION) {
            return lower_next_value_for(args, line);
        }
        // `sqlparser` folds `column.Method(args)`, where `column` is a plain
        // identifier, into a dotted function name.
        if let Some((receiver, method)) = split_geography_method(&name) {
            return Ok(ir::Expr::MethodCall {
                receiver: Box::new(receiver),
                name: method,
                args,
            });
        }
    }
    let within_group = function
        .within_group
        .iter()
        .map(|expr| lower_order_expr(expr, line))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ir::Expr::Function {
        name,
        args,
        distinct,
        over,
        within_group,
    })
}

fn lower_window_frame(frame: &ast::WindowFrame, line: u32) -> Result<ir::WindowFrame, EngineError> {
    let units = match frame.units {
        ast::WindowFrameUnits::Rows => ir::WindowFrameUnits::Rows,
        ast::WindowFrameUnits::Range => ir::WindowFrameUnits::Range,
        ast::WindowFrameUnits::Groups => return unsupported("GROUPS window frame", line),
    };
    let start_bound = lower_window_frame_bound(&frame.start_bound, line)?;
    let end_bound = match &frame.end_bound {
        Some(end) => lower_window_frame_bound(end, line)?,
        None => ir::WindowFrameBound::CurrentRow,
    };
    if matches!(start_bound, ir::WindowFrameBound::UnboundedFollowing) {
        return Err(EngineError::new(
            4191,
            15,
            1,
            "The window frame bound 'UNBOUNDED FOLLOWING' cannot be used as the start of a frame.",
            line,
        ));
    }
    if matches!(end_bound, ir::WindowFrameBound::UnboundedPreceding) {
        return Err(EngineError::new(
            4192,
            15,
            1,
            "The window frame bound 'UNBOUNDED PRECEDING' cannot be used as the end of a frame.",
            line,
        ));
    }
    // SQL Server only accepts UNBOUNDED and CURRENT ROW for RANGE. Numeric
    // offsets are a ROWS feature; accepting them here would answer a query
    // the production server rejects.
    if units == ir::WindowFrameUnits::Range
        && (matches!(
            start_bound,
            ir::WindowFrameBound::Preceding(_) | ir::WindowFrameBound::Following(_)
        ) || matches!(
            end_bound,
            ir::WindowFrameBound::Preceding(_) | ir::WindowFrameBound::Following(_)
        ))
    {
        return Err(EngineError::new(
            4194,
            15,
            1,
            "RANGE is only supported with UNBOUNDED and CURRENT ROW window frame delimiters.",
            line,
        ));
    }
    // A frame whose start is FOLLOWING and whose end is CURRENT ROW or
    // PRECEDING is empty in every row; SQL Server rejects the syntax.
    if matches!(start_bound, ir::WindowFrameBound::Following(_))
        && matches!(
            end_bound,
            ir::WindowFrameBound::CurrentRow | ir::WindowFrameBound::Preceding(_)
        )
    {
        return Err(EngineError::new(
            102,
            15,
            1,
            "Incorrect syntax near the window frame bound.",
            line,
        ));
    }
    if matches!(start_bound, ir::WindowFrameBound::CurrentRow)
        && matches!(end_bound, ir::WindowFrameBound::Preceding(_))
    {
        return Err(EngineError::new(
            102,
            15,
            1,
            "Incorrect syntax near the window frame bound.",
            line,
        ));
    }
    Ok(ir::WindowFrame {
        units,
        start_bound,
        end_bound,
    })
}

fn lower_window_frame_bound(
    bound: &ast::WindowFrameBound,
    line: u32,
) -> Result<ir::WindowFrameBound, EngineError> {
    match bound {
        ast::WindowFrameBound::CurrentRow => Ok(ir::WindowFrameBound::CurrentRow),
        ast::WindowFrameBound::Preceding(None) => Ok(ir::WindowFrameBound::UnboundedPreceding),
        ast::WindowFrameBound::Preceding(Some(expr)) => Ok(ir::WindowFrameBound::Preceding(
            Box::new(lower_expr(expr, line)?),
        )),
        ast::WindowFrameBound::Following(None) => Ok(ir::WindowFrameBound::UnboundedFollowing),
        ast::WindowFrameBound::Following(Some(expr)) => Ok(ir::WindowFrameBound::Following(
            Box::new(lower_expr(expr, line)?),
        )),
    }
}

/// The `geography` instance methods T-SQL spells `value.Method(args)`. Only
/// the ones the corpus calls are recognised; anything else stays a function
/// call so a user schema's `schema.function()` keeps working.
const GEOGRAPHY_METHODS: &[&str] = &["STDISTANCE"];

/// Splits `receiver.Method` into the receiver expression and the method name,
/// when the last segment names a known geography method.
fn split_geography_method(name: &str) -> Option<(ir::Expr, String)> {
    let (receiver, method) = name.rsplit_once('.')?;
    if !GEOGRAPHY_METHODS
        .iter()
        .any(|known| method.eq_ignore_ascii_case(known))
    {
        return None;
    }
    let mut parts: Vec<String> = receiver.split('.').map(str::to_owned).collect();
    let receiver = if parts.len() == 1 {
        // A session variable receiver (`@p.STDistance(…)`) must lower through
        // the same `@` rule as any other identifier reference.
        lower_ident(&parts.remove(0))
    } else {
        ir::Expr::CompoundIdentifier(parts)
    };
    Some((receiver, method.to_owned()))
}

/// Lowers the rewritten `GEOGRAPHY::Point(lat, lon, srid)` call.
fn lower_geography_point(args: Vec<ir::Expr>, line: u32) -> Result<ir::Expr, EngineError> {
    let [lat, lon, srid] = <[ir::Expr; 3]>::try_from(args).map_err(|_| {
        EngineError::new(
            174,
            15,
            1,
            "The GEOGRAPHY::Point method requires 3 arguments.",
            line,
        )
    })?;
    Ok(ir::Expr::GeographyPoint {
        lat: Box::new(lat),
        lon: Box::new(lon),
        srid: Box::new(srid),
    })
}

/// Lowers the rewritten `NEXT VALUE FOR [schema.]name` call.
fn lower_next_value_for(args: Vec<ir::Expr>, line: u32) -> Result<ir::Expr, EngineError> {
    let [ir::Expr::Literal(SqlValue::String(name))] = <[ir::Expr; 1]>::try_from(args)
        .map_err(|_| EngineError::syntax("NEXT VALUE FOR requires a sequence name", line))?
    else {
        return Err(EngineError::syntax(
            "NEXT VALUE FOR requires a sequence name",
            line,
        ));
    };
    Ok(ir::Expr::NextValueFor(name))
}

/// Lowers `root.Method(args)`, the shape `sqlparser` produces when the
/// receiver is not a plain identifier (a constructor call, a cast, …).
fn lower_field_access(
    root: &SqlExpr,
    access_chain: &[ast::AccessExpr],
    line: u32,
) -> Result<ir::Expr, EngineError> {
    let [ast::AccessExpr::Dot(SqlExpr::Function(function))] = access_chain else {
        return unsupported("field access", line);
    };
    let name = object_name(&function.name, line)?;
    if !GEOGRAPHY_METHODS
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
    {
        return unsupported(format!("method {name}"), line);
    }
    if function.over.is_some() {
        return unsupported("window method", line);
    }
    Ok(ir::Expr::MethodCall {
        receiver: Box::new(lower_expr(root, line)?),
        name,
        args: lower_function_arguments(function, line)?,
    })
}

fn lower_function_arguments(
    function: &ast::Function,
    line: u32,
) -> Result<Vec<ir::Expr>, EngineError> {
    match &function.args {
        FunctionArguments::None => Ok(Vec::new()),
        FunctionArguments::List(list) => {
            // A method call has no aggregate semantics, so `DISTINCT` is never
            // meaningful there.
            if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
                return unsupported("function argument modifier", line);
            }
            lower_argument_list(list, line)
        }
        FunctionArguments::Subquery(_) => unsupported("function subquery argument", line),
    }
}

/// Lowers a scalar or aggregate call, reporting the `DISTINCT` aggregate
/// modifier alongside the arguments. Only the aggregates SQL Server accepts it
/// on keep it; anything else is still an unsupported form.
fn lower_function_call_arguments(
    function: &ast::Function,
    name: &str,
    line: u32,
) -> Result<(Vec<ir::Expr>, bool), EngineError> {
    match &function.args {
        FunctionArguments::None => Ok((Vec::new(), false)),
        FunctionArguments::List(list) => {
            if !list.clauses.is_empty() {
                return unsupported("function argument modifier", line);
            }
            let distinct = match list.duplicate_treatment {
                None | Some(ast::DuplicateTreatment::All) => false,
                Some(ast::DuplicateTreatment::Distinct) => true,
            };
            if distinct
                && !matches!(
                    name.to_uppercase().as_str(),
                    "COUNT" | "COUNT_BIG" | "SUM" | "AVG"
                )
            {
                return unsupported(format!("DISTINCT in {name}()"), line);
            }
            Ok((lower_argument_list(list, line)?, distinct))
        }
        FunctionArguments::Subquery(_) => unsupported("function subquery argument", line),
    }
}

fn lower_argument_list(
    list: &ast::FunctionArgumentList,
    line: u32,
) -> Result<Vec<ir::Expr>, EngineError> {
    list.args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => lower_expr(expr, line),
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => Ok(ir::Expr::Star),
            FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                Ok(ir::Expr::QualifiedWildcard(object_name(name, line)?))
            }
            _ => unsupported("named function argument", line),
        })
        .collect()
}

/// Splits the flattened T-SQL XML method call `<receiver>.<method>` out of an
/// object name. `SPLIT.Col.value` arrives as three parts; `CAST(…).value(…)`
/// arrives as a compound field access and is handled at the call site.
fn split_xml_method(
    name: &ast::ObjectName,
    line: u32,
) -> Result<Option<(Vec<String>, &'static str)>, EngineError> {
    let parts = object_name_parts(name, line)?;
    let Some((method, receiver)) = parts.split_last() else {
        return Ok(None);
    };
    let Some(method) = xml_method_name(method) else {
        return Ok(None);
    };
    if receiver.is_empty() {
        return Ok(None);
    }
    Ok(Some((receiver.to_vec(), method)))
}

fn xml_method_name(method: &str) -> Option<&'static str> {
    Some(match method.to_ascii_lowercase().as_str() {
        "value" => "value",
        "nodes" => "nodes",
        "query" => "query",
        "exist" => "exist",
        _ => return None,
    })
}

fn compound_expr(parts: Vec<String>) -> ir::Expr {
    match parts.as_slice() {
        [single] => ir::Expr::Identifier(single.clone()),
        _ => ir::Expr::CompoundIdentifier(parts),
    }
}

fn lower_xml_method_call(
    receiver: ir::Expr,
    method: &str,
    function: &ast::Function,
    line: u32,
) -> Result<ir::Expr, EngineError> {
    match method {
        "value" => lower_xml_value(receiver, function, line),
        // `query('.')` returns the node itself. A `nodes()` row stores the
        // node's content, so identity is exactly that content.
        "query" => {
            let args = lower_function_arguments(function, line)?;
            match args.as_slice() {
                [ir::Expr::Literal(SqlValue::String(path))] if path.trim() == "." => Ok(receiver),
                _ => unsupported("XML query() path", line),
            }
        }
        "nodes" => unsupported("XML nodes() outside FROM", line),
        other => unsupported(format!("XML {other}()"), line),
    }
}

/// `expr.value('.', '<type>')`: the node text coerced to the named type.
fn lower_xml_value(
    receiver: ir::Expr,
    function: &ast::Function,
    line: u32,
) -> Result<ir::Expr, EngineError> {
    if function.over.is_some() {
        return unsupported("XML value() window", line);
    }
    let args = lower_function_arguments(function, line)?;
    if args.len() != 2 {
        return unsupported("XML value() arguments", line);
    }
    let path = string_argument(&args[0], "XML value() path", line)?;
    let type_name = string_argument(&args[1], "XML value() type", line)?;
    Ok(ir::Expr::XmlValue {
        expr: Box::new(receiver),
        path,
        data_type: parse_data_type_text(&type_name, line)?,
    })
}

fn string_argument(expr: &ir::Expr, construct: &str, line: u32) -> Result<String, EngineError> {
    match expr {
        ir::Expr::Literal(SqlValue::String(text)) => Ok(text.clone()),
        _ => unsupported(construct, line),
    }
}

fn lower_value(value: &Value, line: u32) -> Result<SqlValue, EngineError> {
    match value {
        Value::Number(text, _) => Ok(parse_number(text)),
        Value::SingleQuotedString(text)
        | Value::DoubleQuotedString(text)
        | Value::NationalStringLiteral(text) => Ok(SqlValue::String(text.clone())),
        Value::HexStringLiteral(text) => {
            let bytes = decode_hex(text)
                .ok_or_else(|| EngineError::syntax("malformed binary literal", line))?;
            Ok(SqlValue::Binary(bytes))
        }
        Value::Boolean(value) => Ok(SqlValue::Bit(*value)),
        Value::Null => Ok(SqlValue::Null),
        other => unsupported(format!("literal {other}"), line),
    }
}

/// SQL Server parses an untyped numeric literal as `int`, then `bigint`, then
/// `decimal`; anything with a decimal point or exponent becomes `numeric`.
fn parse_number(text: &str) -> SqlValue {
    if let Ok(value) = text.parse::<i32>() {
        return SqlValue::Int(value);
    }
    if let Ok(value) = text.parse::<i64>() {
        return SqlValue::BigInt(value);
    }
    if let Ok(value) = text.parse::<rust_decimal::Decimal>() {
        return SqlValue::Decimal(value);
    }
    text.parse::<f64>().map_or(SqlValue::Null, SqlValue::Float)
}

fn decode_hex(digits: &str) -> Option<Vec<u8>> {
    if !digits.is_ascii() || !digits.len().is_multiple_of(2) {
        return None;
    }
    let bytes = digits.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut index = 0;
    while index < bytes.len() {
        let text = std::str::from_utf8(&bytes[index..index + 2]).ok()?;
        out.push(u8::from_str_radix(text, 16).ok()?);
        index += 2;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Names and types
// ---------------------------------------------------------------------------

fn object_name(name: &ast::ObjectName, line: u32) -> Result<String, EngineError> {
    Ok(object_name_parts(name, line)?.join("."))
}

fn object_name_parts(name: &ast::ObjectName, line: u32) -> Result<Vec<String>, EngineError> {
    let mut parts = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(ident) => parts.push(ident.value.clone()),
            ObjectNamePart::Function(_) => return unsupported("function object name", line),
        }
    }
    Ok(parts)
}

fn lower_data_type(data_type: &DataType, line: u32) -> Result<SqlType, EngineError> {
    lower_data_type_with_character_default(data_type, 1, line)
}

/// `CAST`/`CONVERT` default an omitted character length to 30, unlike a table
/// column, which defaults to 1.
fn lower_cast_data_type(data_type: &DataType, line: u32) -> Result<SqlType, EngineError> {
    lower_data_type_with_character_default(data_type, 30, line)
}

fn lower_data_type_with_character_default(
    data_type: &DataType,
    character_default: u16,
    line: u32,
) -> Result<SqlType, EngineError> {
    Ok(match data_type {
        DataType::TinyInt(_) => SqlType::TinyInt,
        DataType::SmallInt(_) => SqlType::SmallInt,
        DataType::Int(_) | DataType::Integer(_) | DataType::Int4(_) => SqlType::Int,
        DataType::BigInt(_) | DataType::Int8(_) => SqlType::BigInt,
        DataType::Boolean => SqlType::Bit,
        DataType::Bit(_) => SqlType::Bit,
        DataType::Decimal(info) | DataType::Numeric(info) | DataType::Dec(info) => {
            let (precision, scale) = decimal_info(info, line)?;
            SqlType::Decimal { precision, scale }
        }
        DataType::Float(_) => SqlType::Float,
        DataType::Real | DataType::Float4 | DataType::Float32 => SqlType::Real,
        DataType::Char(length) | DataType::Character(length) => SqlType::Char {
            length: character_length(length, character_default, line)?,
        },
        DataType::Varchar(length)
        | DataType::CharacterVarying(length)
        | DataType::CharVarying(length) => SqlType::VarChar {
            length: character_length(length, character_default, line)?,
        },
        DataType::Nvarchar(length) => SqlType::NVarChar {
            length: character_length(length, character_default, line)?,
        },
        DataType::Binary(length) => SqlType::Binary {
            length: binary_length(*length, character_default, line)?,
        },
        DataType::Varbinary(length) => SqlType::VarBinary {
            length: binary_length(
                length.as_ref().map(|length| match length {
                    ast::BinaryLength::IntegerLength { length } => *length,
                    ast::BinaryLength::Max => u64::from(MAX_LENGTH),
                }),
                character_default,
                line,
            )?,
        },
        DataType::Date => SqlType::Date,
        DataType::Time(scale, timezone) => {
            if *timezone != ast::TimezoneInfo::None
                && *timezone != ast::TimezoneInfo::WithoutTimeZone
            {
                return unsupported("TIME WITH TIME ZONE", line);
            }
            SqlType::Time {
                scale: scale.map_or(7, |scale| u8::try_from(scale).unwrap_or(7)),
            }
        }
        DataType::Datetime(_) => SqlType::DateTime,
        DataType::Custom(name, arguments) => {
            let name = object_name(name, line)?.to_uppercase();
            let first = arguments.first();
            let length = || {
                first.and_then(|value| {
                    if value.eq_ignore_ascii_case("max") {
                        Some(MAX_LENGTH)
                    } else {
                        value.parse::<u16>().ok()
                    }
                })
            };
            match name.as_str() {
                "DATETIME" => SqlType::DateTime,
                "DATETIME2" => SqlType::DateTime2 {
                    scale: first
                        .and_then(|value| value.parse::<u8>().ok())
                        .unwrap_or(7),
                },
                "DATETIMEOFFSET" => SqlType::DateTime2 {
                    scale: first
                        .and_then(|value| value.parse::<u8>().ok())
                        .unwrap_or(7),
                },
                "SMALLDATETIME" => SqlType::SmallDateTime,
                "DATE" => SqlType::Date,
                "TIME" => SqlType::Time {
                    scale: first
                        .and_then(|value| value.parse::<u8>().ok())
                        .unwrap_or(7),
                },
                "BIT" => SqlType::Bit,
                "MONEY" => SqlType::Money,
                "SMALLMONEY" => SqlType::SmallMoney,
                "UNIQUEIDENTIFIER" => SqlType::UniqueIdentifier,
                "XML" => SqlType::Xml,
                "GEOGRAPHY" => SqlType::Geography,
                "SYSNAME" => SqlType::NVarChar { length: 128 },
                "TEXT" => SqlType::VarChar { length: MAX_LENGTH },
                "NTEXT" => SqlType::NVarChar { length: MAX_LENGTH },
                "IMAGE" => SqlType::VarBinary { length: MAX_LENGTH },
                "SQL_VARIANT" => SqlType::NVarChar { length: MAX_LENGTH },
                "NCHAR" => SqlType::NChar {
                    length: length().unwrap_or(1),
                },
                "NVARCHAR" => SqlType::NVarChar {
                    length: length().unwrap_or(1),
                },
                "CHAR" => SqlType::Char {
                    length: length().unwrap_or(1),
                },
                "VARCHAR" => SqlType::VarChar {
                    length: length().unwrap_or(1),
                },
                "BINARY" => SqlType::Binary {
                    length: length().unwrap_or(1),
                },
                "VARBINARY" => SqlType::VarBinary {
                    length: length().unwrap_or(1),
                },
                "NUMERIC" | "DECIMAL" => SqlType::Decimal {
                    precision: first
                        .and_then(|value| value.parse::<u8>().ok())
                        .unwrap_or(18),
                    scale: arguments
                        .get(1)
                        .and_then(|value| value.parse::<u8>().ok())
                        .unwrap_or(0),
                },
                "FLOAT" => SqlType::Float,
                "REAL" => SqlType::Real,
                "INT" | "INTEGER" => SqlType::Int,
                "BIGINT" => SqlType::BigInt,
                "SMALLINT" => SqlType::SmallInt,
                "TINYINT" => SqlType::TinyInt,
                other => return unsupported(format!("data type {other}"), line),
            }
        }
        other => return unsupported(format!("data type {other}"), line),
    })
}

fn decimal_info(info: &ExactNumberInfo, line: u32) -> Result<(u8, u8), EngineError> {
    let (precision, scale) = match info {
        ExactNumberInfo::None => (18, 0),
        ExactNumberInfo::Precision(precision) => (*precision, 0),
        ExactNumberInfo::PrecisionAndScale(precision, scale) => {
            (*precision, u64::try_from(*scale).unwrap_or(u64::MAX))
        }
    };
    let precision = u8::try_from(precision)
        .map_err(|_| EngineError::syntax("numeric precision out of range", line))?;
    let scale =
        u8::try_from(scale).map_err(|_| EngineError::syntax("numeric scale out of range", line))?;
    Ok((precision, scale))
}

fn character_length(
    length: &Option<ast::CharacterLength>,
    default: u16,
    line: u32,
) -> Result<u16, EngineError> {
    match length {
        None => Ok(default),
        Some(ast::CharacterLength::Max) => Ok(MAX_LENGTH),
        Some(ast::CharacterLength::IntegerLength { length, .. }) => u16::try_from(*length)
            .map_err(|_| EngineError::syntax("character length out of range", line)),
    }
}

fn binary_length(length: Option<u64>, default: u16, line: u32) -> Result<u16, EngineError> {
    match length {
        None => Ok(default),
        Some(length) if length == u64::from(MAX_LENGTH) => Ok(MAX_LENGTH),
        Some(length) => u16::try_from(length)
            .map_err(|_| EngineError::syntax("binary length out of range", line)),
    }
}
