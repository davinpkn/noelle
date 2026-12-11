//! Parser and expression acceptance tests for S2 (C6-C12).

use noelle_engine::catalog::{Catalog, Table, TableColumn};
use noelle_engine::frontend::parse_batch;
use noelle_engine::ir;
use noelle_engine::{Engine, Session};
use noelle_types::{ResultSet, SqlType, SqlValue};

fn table(name: &str, columns: Vec<TableColumn>, rows: Vec<Vec<SqlValue>>) -> Table {
    let mut table = Table::new("dbo", name, columns);
    table.rows = rows;
    table
}

fn int(name: &str) -> TableColumn {
    TableColumn::not_null(name, SqlType::Int)
}

fn nullable_int(name: &str) -> TableColumn {
    TableColumn::nullable(name, SqlType::Int)
}

fn v(value: i32) -> SqlValue {
    SqlValue::Int(value)
}

/// Three related tables plus one table for subqueries and aggregates:
///
/// `parent` 1,2,3; `child` rows for 1 and 2 (2 has two children);
/// `leaf` rows for the children of 1 and 2, none for 3.
fn fixture() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").expect("demo database");
    database.insert_table(table(
        "parent",
        vec![int("id")],
        vec![vec![v(1)], vec![v(2)], vec![v(3)]],
    ));
    database.insert_table(table(
        "child",
        vec![int("id"), int("parent_id")],
        vec![vec![v(10), v(1)], vec![v(20), v(2)], vec![v(21), v(2)]],
    ));
    database.insert_table(table(
        "leaf",
        vec![int("id"), int("child_id"), int("weight")],
        vec![
            vec![v(100), v(10), v(5)],
            vec![v(200), v(20), v(7)],
            vec![v(201), v(21), v(9)],
            vec![v(202), v(21), v(9)],
        ],
    ));
    database.insert_table(table(
        "measurement",
        vec![int("id"), nullable_int("value")],
        vec![
            vec![v(1), v(1)],
            vec![v(2), v(1)],
            vec![v(3), v(2)],
            vec![v(4), SqlValue::Null],
        ],
    ));
    Engine::with_catalog(catalog)
}

fn session() -> Session {
    Session::new("demo", "sa")
}

fn run(engine: &Engine, session: &mut Session, sql: &str) -> Vec<ResultSet> {
    let outcome = engine.execute(session, sql);
    assert!(
        outcome.error.is_none(),
        "query failed: {:?}\nSQL: {sql}",
        outcome.error
    );
    outcome.result_sets
}

fn scalar(engine: &Engine, sql: &str) -> SqlValue {
    let sets = run(engine, &mut session(), sql);
    let result = sets.into_iter().next().expect("a result set");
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
fn select_assigns_variable() {
    // Parser layer: the assignment form becomes its own statement, not a
    // projection that compares `@x` with `5`.
    let statements = parse_batch("SELECT @x = 5").expect("assignment select parses");
    let [ir::Statement::SelectAssign(assign)] = statements.as_slice() else {
        panic!("expected a SelectAssign, found {statements:?}");
    };
    assert_eq!(assign.targets, vec!["x".to_owned()]);
    assert_eq!(
        assign
            .query
            .select()
            .expect("a select block")
            .projection
            .len(),
        1
    );

    // Execution layer: the variable holds the value and no result set is
    // produced for the assignment itself.
    let engine = fixture();
    let mut session = session();
    let mut sets = run(
        &engine,
        &mut session,
        "DECLARE @x int = 1\nSELECT @x = 5\nSELECT @x AS x",
    );
    let result = sets.pop().expect("the final SELECT returns a row");
    assert!(
        sets.is_empty(),
        "the assignment adds no result set: {sets:?}"
    );
    assert_eq!(result.rows, vec![vec![v(5)]]);

    // A projection assignment takes the value of the last row.
    let sets = run(
        &engine,
        &mut session,
        "DECLARE @last int = 0\nSELECT @last = id FROM parent ORDER BY id\nSELECT @last AS last",
    );
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].rows, vec![vec![v(3)]]);

    // An assignment over no rows leaves the variable unchanged.
    let sets = run(
        &engine,
        &mut session,
        "DECLARE @kept int = 42\nSELECT @kept = id FROM parent WHERE id = 99\nSELECT @kept AS kept",
    );
    assert_eq!(sets[0].rows, vec![vec![v(42)]]);

    // Several targets in one assignment select.
    let sets = run(
        &engine,
        &mut session,
        "DECLARE @a int\nDECLARE @b int\n\
         SELECT @a = id, @b = parent_id FROM child WHERE id = 20\n\
         SELECT @a AS a, @b AS b",
    );
    assert_eq!(sets[0].rows, vec![vec![v(20), v(2)]]);
}

#[test]
fn substring_accepts_expression() {
    // Parser layer: the SQL-standard SUBSTRING node lowers to the function
    // call the executor knows, with all three arguments.
    let statements =
        parse_batch("SELECT SUBSTRING(CASE WHEN 1 = 1 THEN 'abcd' END, 2, 2)").expect("parses");
    let ir::Statement::Select(query) = &statements[0] else {
        panic!("expected a SELECT, found {statements:?}");
    };
    let select = query.select().expect("a single select block");
    let ir::Expr::Function { name, args, .. } = &select.projection[0].expr else {
        panic!("expected a function call, found {:?}", select.projection[0]);
    };
    assert_eq!(name, "SUBSTRING");
    assert_eq!(args.len(), 3);

    // Execution layer.
    assert_eq!(
        scalar(
            &fixture(),
            "SELECT SUBSTRING(CASE WHEN 1 = 1 THEN 'abcd' END, 2, 2)"
        ),
        SqlValue::String("bc".to_owned())
    );
    assert_eq!(
        scalar(&fixture(), "SELECT SUBSTRING('sd12345', 3, 5)"),
        SqlValue::String("12345".to_owned())
    );
}

#[test]
fn in_subquery() {
    // Parser layer: `IN (SELECT …)` keeps the subquery, rather than being
    // rejected as an unsupported expression.
    let statements = parse_batch("SELECT id FROM parent WHERE id IN (SELECT parent_id FROM child)")
        .expect("IN subquery parses");
    let ir::Statement::Select(query) = &statements[0] else {
        panic!("expected a SELECT, found {statements:?}");
    };
    let select = query.select().expect("a single select block");
    let Some(ir::Expr::InSubquery { negated, .. }) = select.selection.as_ref() else {
        panic!("expected an IN subquery, found {:?}", select.selection);
    };
    assert!(!negated);

    // Execution layer: the filter keeps exactly the rows the subquery returns.
    let engine = fixture();
    let result = run(
        &engine,
        &mut session(),
        "SELECT id FROM parent WHERE id IN (SELECT parent_id FROM child) ORDER BY id",
    );
    assert_eq!(strings(&result[0], 0), vec!["1", "2"]);

    // NULL semantics: a non-match against a set containing NULL is unknown,
    // so `NOT IN` returns no rows at all.
    let result = run(
        &engine,
        &mut session(),
        "SELECT id FROM parent WHERE id IN (SELECT value FROM measurement) ORDER BY id",
    );
    assert_eq!(strings(&result[0], 0), vec!["1", "2"]);
    let result = run(
        &engine,
        &mut session(),
        "SELECT id FROM parent WHERE id NOT IN (SELECT value FROM measurement)",
    );
    assert!(
        result[0].rows.is_empty(),
        "a NULL in the subquery makes NOT IN unknown for every row"
    );
    let result = run(
        &engine,
        &mut session(),
        "SELECT id FROM parent \
          WHERE id NOT IN (SELECT value FROM measurement WHERE value IS NOT NULL) \
          ORDER BY id",
    );
    assert_eq!(strings(&result[0], 0), vec!["3"]);

    // A correlated subquery sees the current outer row.
    let result = run(
        &engine,
        &mut session(),
        "SELECT id FROM parent \
          WHERE id IN (SELECT child.parent_id FROM child WHERE child.id > parent.id * 10) \
          ORDER BY id",
    );
    assert_eq!(strings(&result[0], 0), vec!["2"]);
}

#[test]
fn count_distinct() {
    // Parser layer: DISTINCT survives on the aggregate call.
    let statements = parse_batch("SELECT COUNT(DISTINCT value) FROM measurement")
        .expect("COUNT(DISTINCT) parses");
    let ir::Statement::Select(query) = &statements[0] else {
        panic!("expected a SELECT, found {statements:?}");
    };
    let select = query.select().expect("a single select block");
    let ir::Expr::Function { distinct, .. } = &select.projection[0].expr else {
        panic!("expected an aggregate, found {:?}", select.projection[0]);
    };
    assert!(distinct);

    // Execution layer: 4, 4, 5, NULL counts as two distinct non-null values.
    assert_eq!(
        scalar(&fixture(), "SELECT COUNT(DISTINCT value) FROM measurement"),
        v(2)
    );
    // The plain aggregate still counts rows and non-null arguments.
    assert_eq!(
        scalar(&fixture(), "SELECT COUNT(value) FROM measurement"),
        v(3)
    );
    assert_eq!(scalar(&fixture(), "SELECT COUNT(*) FROM measurement"), v(4));

    // DISTINCT applies per group, not across the whole table.
    let result = run(
        &fixture(),
        &mut session(),
        "SELECT child_id, COUNT(DISTINCT weight) AS weights FROM leaf \
         GROUP BY child_id ORDER BY child_id",
    );
    let weights: Vec<i32> = result[0]
        .rows
        .iter()
        .map(|row| {
            let SqlValue::Int(value) = row[1] else {
                panic!("weight count is not an int: {:?}", row[1]);
            };
            value
        })
        .collect();
    assert_eq!(weights, vec![1, 1, 1]);
}

#[test]
fn nested_join_matches_parenthesized() {
    let engine = fixture();
    let mut session = session();

    // The unparenthesized chain means `parent LEFT JOIN (child INNER JOIN
    // leaf ON …) ON …`: parent 3 has no child and must survive, while the
    // inner join first pairs every child with its leaves.
    let flat = run(
        &engine,
        &mut session,
        "SELECT parent.id, child.id, leaf.id \
           FROM parent LEFT JOIN child INNER JOIN leaf ON leaf.child_id = child.id \
                       ON child.parent_id = parent.id \
          ORDER BY parent.id",
    );
    let parenthesized = run(
        &engine,
        &mut session,
        "SELECT parent.id, child.id, leaf.id \
           FROM parent LEFT JOIN (child INNER JOIN leaf ON leaf.child_id = child.id) \
                       ON child.parent_id = parent.id \
          ORDER BY parent.id",
    );

    let flat_rows = &flat[0].rows;
    assert_eq!(flat_rows, &parenthesized[0].rows);
    // Parent 3 survives with NULLs; parent 1's child is paired with leaf 100
    // because it is the left input of the LEFT join.
    assert_eq!(
        flat_rows,
        &vec![
            vec![v(1), v(10), v(100)],
            vec![v(2), v(20), v(200)],
            vec![v(2), v(21), v(201)],
            vec![v(2), v(21), v(202)],
            vec![v(3), SqlValue::Null, SqlValue::Null],
        ]
    );

    // A chain where the delayed join is on the right of an INNER join.
    let flat = run(
        &engine,
        &mut session,
        "SELECT parent.id, child.id, leaf.id \
           FROM parent INNER JOIN child INNER JOIN leaf ON leaf.child_id = child.id \
                       ON child.parent_id = parent.id \
          ORDER BY parent.id, leaf.id",
    );
    assert_eq!(
        flat[0].rows,
        vec![
            vec![v(1), v(10), v(100)],
            vec![v(2), v(20), v(200)],
            vec![v(2), v(21), v(201)],
            vec![v(2), v(21), v(202)],
        ]
    );

    // The same chain with both hint spellings the corpus uses: `WITH
    // (NOLOCK)` and the legacy `(NOLOCK)` without `WITH`.
    let hinted = run(
        &engine,
        &mut session,
        "SELECT parent.id, child.id, leaf.id \
           FROM parent LEFT JOIN child (NOLOCK) INNER JOIN leaf WITH (NOLOCK) \
                       ON leaf.child_id = child.id \
                       ON child.parent_id = parent.id \
          ORDER BY parent.id",
    );
    assert_eq!(hinted[0].rows, parenthesized[0].rows);
}

#[test]
fn apply_top_in_view() {
    // Parser layer: the view body with `CROSS APPLY (SELECT TOP 1 …)` parses.
    let create = "CREATE VIEW heaviest AS \
                  SELECT child.parent_id AS parent_id, heaviest.weight AS weight \
                    FROM child CROSS APPLY (SELECT TOP 1 leaf.weight \
                                              FROM leaf \
                                             WHERE leaf.child_id = child.id \
                                             ORDER BY leaf.weight DESC) heaviest";
    parse_batch(create).expect("the view body parses");

    // Execution layer: the view returns the top row per outer row.
    let engine = fixture();
    let mut session = session();
    let sets = run(&engine, &mut session, create);
    assert!(sets.is_empty(), "CREATE VIEW returns no result set");

    let result = run(
        &engine,
        &mut session,
        "SELECT parent_id, weight FROM heaviest ORDER BY parent_id",
    );
    assert_eq!(
        result[0].rows,
        vec![vec![v(1), v(5)], vec![v(2), v(7)], vec![v(2), v(9)]],
        "one row per child, each with its heaviest leaf"
    );

    // `OUTER APPLY` keeps outer rows with no matching inner row.
    let create = "CREATE VIEW maybe_heaviest AS \
                  SELECT child.id AS child_id, heaviest.weight AS weight \
                    FROM child OUTER APPLY (SELECT TOP 1 leaf.weight \
                                               FROM leaf \
                                              WHERE leaf.child_id = child.id \
                                                AND leaf.weight > 99 \
                                              ORDER BY leaf.weight DESC) heaviest";
    run(&engine, &mut session, create);
    let result = run(
        &engine,
        &mut session,
        "SELECT child_id, weight FROM maybe_heaviest ORDER BY child_id",
    );
    assert_eq!(
        result[0].rows,
        vec![
            vec![v(10), SqlValue::Null],
            vec![v(20), SqlValue::Null],
            vec![v(21), SqlValue::Null],
        ]
    );
}

/// The reference schema is private: the check runs when its path is provided
/// through `NOELLE_EXTERNAL_SCHEMA` and reports a skip otherwise.
///
/// The repository deliberately holds no corpus identifiers; the assertions
/// below are about every view in the file, not about a list of names.
fn schema_path() -> Option<String> {
    std::env::var("NOELLE_EXTERNAL_SCHEMA").ok()
}

fn batches(source: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut batch: Vec<&str> = Vec::new();
    let mut start = 1_usize;
    for (index, line) in source.lines().enumerate() {
        if line.trim().eq_ignore_ascii_case("GO") {
            out.push((start, batch.join("\n")));
            batch.clear();
            start = index + 2;
        } else {
            batch.push(line);
        }
    }
    if !batch.is_empty() {
        out.push((start, batch.join("\n")));
    }
    out
}

/// A batch is a view when its first significant word is `CREATE`/`ALTER …
/// VIEW`.
fn is_view(text: &str) -> bool {
    let trimmed = text.trim_start().to_uppercase();
    ["CREATE VIEW", "CREATE OR ALTER VIEW", "ALTER VIEW"]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

#[test]
fn view_without_eof_error() {
    let Some(path) = schema_path() else {
        eprintln!("skipped: set NOELLE_EXTERNAL_SCHEMA to the reference schema");
        return;
    };
    let source = std::fs::read_to_string(&path).expect("the external schema is readable");

    let mut parsed = 0_usize;
    let mut deferred = Vec::new();
    for (line, text) in batches(&source) {
        if !is_view(&text) {
            continue;
        }
        match parse_batch(&text) {
            Ok(statements) => {
                assert!(
                    statements
                        .iter()
                        .any(|statement| matches!(statement, ir::Statement::CreateView(_))),
                    "a view at line {line} parsed without a CREATE VIEW"
                );
                parsed += 1;
            }
            Err(error) => {
                // A truncation is the failure this check rules out: the view
                // must parse or name the construct it needs.
                assert!(
                    !error.message.contains("EOF") && !error.message.contains("end of statement"),
                    "the view at line {line} still ends in an unexplained truncation: {}",
                    error.message
                );
                assert_eq!(
                    error.number, 51_000,
                    "the view at line {line} fails with an opaque parser error: {}",
                    error.message
                );
                deferred.push(line);
            }
        }
    }

    // The reference schema's view count and the S5 loading threshold.
    assert!(
        parsed + deferred.len() >= 88,
        "expected the reference schema's views, saw {}",
        parsed + deferred.len()
    );
    assert!(
        parsed >= 85,
        "only {parsed} views parse, below the external acceptance threshold"
    );
    eprintln!(
        "views: {parsed} parsed, {} deferred with a named construct",
        deferred.len()
    );
}

#[test]
fn maxrecursion_hint_is_accepted() {
    // TypeORM appends `OPTION (MAXRECURSION 0)` to a recursive CTE.
    let statements = parse_batch(
        "WITH d (dt) AS (\
             SELECT CONVERT(DATETIME, '2024-01-01', 20) \
             UNION ALL \
             SELECT DATEADD(DAY, 1, d.dt) FROM d WHERE d.dt < '2024-01-05'\
         ) \
         SELECT dt FROM d \
         OPTION (MAXRECURSION 0)",
    )
    .expect("the hint is accepted");
    assert_eq!(statements.len(), 1);
}

#[test]
fn offset_and_fetch_accept_parameters() {
    // TypeORM binds the page window, so `OFFSET @8 ROWS FETCH NEXT @9 ROWS
    // ONLY` cannot go through sqlparser's literal-only path.
    let statements =
        parse_batch("SELECT id FROM dbo.items ORDER BY id OFFSET @8 ROWS FETCH NEXT @9 ROWS ONLY")
            .expect("the parameterised window parses");
    let ir::Statement::Select(query) = &statements[0] else {
        panic!("expected a SELECT, found {:?}", statements[0]);
    };
    assert!(matches!(query.offset, Some(ir::Expr::Variable(_))));
    let fetch = query.fetch.as_ref().expect("the fetch is kept");
    assert!(matches!(fetch.quantity, Some(ir::Expr::Variable(_))));
}

#[test]
fn a_cte_owns_exactly_one_statement() {
    // The corpus writes `;WITH … INSERT …` and then another INSERT. The
    // splitter must end the CTE statement at the main INSERT, not swallow the
    // statements that follow.
    let statements = parse_batch(
        ";WITH cte AS (SELECT 1 AS a) \
         INSERT INTO dbo.t SELECT a FROM cte \
         INSERT INTO dbo.t VALUES (2)",
    )
    .expect("the batch parses");
    assert_eq!(statements.len(), 2, "{statements:?}");

    // A recursive CTE kept together with its insert.
    let statements = parse_batch(
        "WITH n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3) \
         INSERT INTO dbo.t SELECT i FROM n",
    )
    .expect("the recursive CTE parses");
    assert_eq!(statements.len(), 1);
}

#[test]
fn insert_source_accepts_parentheses_and_unions() {
    for sql in [
        "INSERT INTO dbo.t SELECT 1 AS a UNION ALL SELECT 2",
        "INSERT INTO dbo.t ( SELECT 3 AS a )",
        "INSERT INTO @t (a) ( SELECT 4 )",
    ] {
        let statements = parse_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error:?}"));
        assert_eq!(statements.len(), 1, "{sql}");
    }
}

#[test]
fn update_is_a_function_inside_a_condition() {
    // `IF UPDATE(col)` is a trigger predicate, not an UPDATE statement.
    let statements = parse_batch(
        "IF NOT UPDATE(email) BEGIN SET @changed = 0 END ELSE BEGIN SET @changed = 1 END",
    )
    .expect("the trigger predicate parses");
    let ir::Statement::If { condition, .. } = &statements[0] else {
        panic!("expected an IF, found {:?}", statements[0]);
    };
    assert!(matches!(condition, ir::Expr::Unary { .. }));
}

#[test]
fn waitfor_keeps_its_delay() {
    let statements = parse_batch("WAITFOR DELAY '00:00:05'\nSELECT 1").expect("WAITFOR parses");
    assert_eq!(statements.len(), 2);
    let ir::Statement::WaitFor { delay } = &statements[0] else {
        panic!("expected WAITFOR, found {:?}", statements[0]);
    };
    assert_eq!(*delay, Some(std::time::Duration::from_secs(5)));

    // `WAITFOR TIME` has no duration to wait for here.
    let statements = parse_batch("WAITFOR TIME '23:59:59'").expect("WAITFOR TIME parses");
    assert!(matches!(
        statements[0],
        ir::Statement::WaitFor { delay: None }
    ));
}

#[test]
fn a_cursor_clause_is_not_part_of_its_query() {
    // `FOR UPDATE OF <col>` is the cursor's locking clause. It must be
    // consumed, not left to start the next statement.
    let statements = parse_batch(
        "DECLARE c CURSOR LOCAL FOR SELECT a FROM dbo.t ORDER BY a FOR UPDATE OF a \
         OPEN c \
         FETCH NEXT FROM c INTO @a",
    )
    .expect("the cursor parses");
    assert_eq!(statements.len(), 3, "{statements:?}");

    // A parenthesised cursor query is still a query.
    let statements = parse_batch(
        "DECLARE c CURSOR LOCAL FOR ( SELECT a FROM dbo.t ) \
         OPEN c",
    )
    .expect("the parenthesised cursor query parses");
    assert_eq!(statements.len(), 2);
}

#[test]
fn with_cte_delete_parses() {
    // sqlparser cannot read a data-modifying CTE over DELETE.
    let statements = parse_batch(
        ";WITH doomed AS (SELECT id FROM dbo.t WHERE id < 3) \
         DELETE FROM dbo.t WHERE id IN (SELECT id FROM doomed)",
    )
    .expect("the CTE delete parses");
    assert_eq!(statements.len(), 1);
    let ir::Statement::Delete(delete) = &statements[0] else {
        panic!("expected a DELETE, found {:?}", statements[0]);
    };
    assert_eq!(delete.with.len(), 1);
}

#[test]
fn database_default_collation_parses() {
    let statements =
        parse_batch("SELECT name FROM dbo.t WHERE name COLLATE DATABASE_DEFAULT = 'x'")
            .expect("DATABASE_DEFAULT resolves to the engine collation");
    assert_eq!(statements.len(), 1);
}

#[test]
fn an_if_branch_may_end_with_a_semicolon_before_else() {
    let statements = parse_batch("IF 1 = 1\n  SELECT 1 AS a;\nELSE\n  SELECT 2 AS a").unwrap();
    let ir::Statement::If { else_branch, .. } = &statements[0] else {
        panic!("expected IF, found {:?}", statements[0]);
    };
    assert_eq!(else_branch.len(), 1);
}

#[test]
fn kill_is_accepted() {
    let statements = parse_batch("KILL 52").expect("KILL parses");
    assert!(matches!(statements[0], ir::Statement::Kill(52)));
}

#[test]
fn update_statistics_is_accepted() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE us (id int); UPDATE STATISTICS us;\nUPDATE STATISTICS us WITH FULLSCAN;\nUPDATE us SET id = 1; SELECT 1",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets.len(), 1);
}
