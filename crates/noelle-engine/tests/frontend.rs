//! Front-end acceptance tests for the frozen IR (C1-C7).

use noelle_engine::frontend::parse_batch;
use noelle_engine::ir::{ExecArgumentValue, Expr, Statement};
use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

#[test]
fn frontend_parses_statement_kinds() {
    let sql = r"
SELECT 1 AS one
INSERT INTO t (a) VALUES (1)
UPDATE t SET a = 2 WHERE id = 1
DELETE FROM t WHERE id = 1
CREATE TABLE t (id int NOT NULL)
IF 1 = 1 PRINT 'if'
WHILE 1 = 0 BREAK
BEGIN TRY PRINT 'try' END TRY BEGIN CATCH PRINT 'catch' END CATCH
EXEC dbo.p @p = 1
GO
CREATE PROCEDURE dbo.p AS
BEGIN
    SELECT 1
END
";
    let all = parse_batch(sql).unwrap();
    let statements: Vec<&Statement> = all
        .iter()
        .filter(|statement| !matches!(statement, Statement::BatchSeparator))
        .collect();

    assert_eq!(statements.len(), 10, "{all:#?}");
    assert!(matches!(statements[0], Statement::Select(_)));
    assert!(matches!(statements[1], Statement::Insert(_)));
    assert!(matches!(statements[2], Statement::Update(_)));
    assert!(matches!(statements[3], Statement::Delete(_)));
    assert!(matches!(statements[4], Statement::CreateTable(_)));
    assert!(matches!(statements[5], Statement::If { .. }));
    assert!(matches!(statements[6], Statement::While { .. }));
    assert!(matches!(statements[7], Statement::TryCatch { .. }));
    assert!(matches!(statements[8], Statement::Exec(_)));
    assert!(matches!(statements[9], Statement::CreateProcedure(_)));
}

#[test]
fn go_separates_batches() {
    let all =
        parse_batch("DECLARE @x int = 1\nPRINT @x\nGO\nDECLARE @x int = 2\nPRINT @x\nGO").unwrap();
    assert_eq!(all.len(), 5, "{all:#?}");
    assert!(matches!(all[0], Statement::Declare { .. }));
    assert!(matches!(all[1], Statement::Print(_)));
    assert!(matches!(all[2], Statement::BatchSeparator));
    let Statement::Declare { declarations } = &all[3] else {
        panic!(
            "expected the second batch to declare @x, found {:?}",
            all[3]
        );
    };
    assert_eq!(
        declarations[0].initial,
        Some(Expr::Literal(SqlValue::Int(2)))
    );

    // The boundary is what resets batch-local state: @x declared in the first
    // batch must not be visible after GO.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(&mut session, "DECLARE @x int = 1\nPRINT @x\nGO\nPRINT @x");
    assert_eq!(outcome.infos[0].message, "1");
    assert_eq!(outcome.error.unwrap().number, 137);
}

#[test]
fn procedure_body_without_semicolons() {
    let sql = r"
CREATE PROCEDURE dbo.p
AS
BEGIN
    SET NOCOUNT ON
    DECLARE @i int = 0
    WHILE @i < 3
    BEGIN
        SET @i = @i + 1
        IF @i = 2 CONTINUE
    END
    RETURN 0
END
";
    let statements = parse_batch(sql).unwrap();
    assert_eq!(statements.len(), 1, "{statements:#?}");
    let Statement::CreateProcedure(procedure) = &statements[0] else {
        panic!("expected CREATE PROCEDURE, found {:?}", statements[0]);
    };
    assert_eq!(procedure.schema.as_deref(), Some("dbo"));
    assert_eq!(procedure.name, "p");
    assert_eq!(procedure.body.len(), 4, "{:#?}", procedure.body);
    assert!(matches!(procedure.body[0], Statement::SetOption { .. }));
    assert!(matches!(procedure.body[1], Statement::Declare { .. }));
    let Statement::While { body, .. } = &procedure.body[2] else {
        panic!("expected WHILE, found {:?}", procedure.body[2]);
    };
    assert_eq!(body.len(), 2, "{body:#?}");
    assert!(matches!(body[0], Statement::SetVariable { .. }));
    let Statement::If { then_branch, .. } = &body[1] else {
        panic!("expected IF, found {:?}", body[1]);
    };
    assert!(matches!(then_branch.as_slice(), [Statement::Continue]));
    assert!(matches!(procedure.body[3], Statement::Return(Some(_))));
}

#[test]
fn exec_named_argument_is_retained() {
    let statements = parse_batch("EXEC dbo.p @p = 1, @q = 'v'").unwrap();
    assert_eq!(statements.len(), 1, "{statements:#?}");
    let Statement::Exec(exec) = &statements[0] else {
        panic!("expected EXEC, found {:?}", statements[0]);
    };
    assert_eq!(exec.procedure, "dbo.p");
    assert_eq!(exec.return_variable, None);
    assert_eq!(exec.arguments.len(), 2, "{:#?}", exec.arguments);
    assert_eq!(exec.arguments[0].name.as_deref(), Some("p"));
    assert_eq!(
        exec.arguments[0].value,
        ExecArgumentValue::Expr(Expr::Literal(SqlValue::Int(1)))
    );
    assert_eq!(exec.arguments[1].name.as_deref(), Some("q"));
    assert_eq!(
        exec.arguments[1].value,
        ExecArgumentValue::Expr(Expr::Literal(SqlValue::String("v".to_owned())))
    );
}

#[test]
fn exec_return_variable_is_retained() {
    let statements = parse_batch("EXEC @rc = dbo.p @p = 1").unwrap();
    assert_eq!(statements.len(), 1, "{statements:#?}");
    let Statement::Exec(exec) = &statements[0] else {
        panic!("expected EXEC, found {:?}", statements[0]);
    };
    assert_eq!(exec.return_variable.as_deref(), Some("rc"));
    assert_eq!(exec.procedure, "dbo.p");
    assert_eq!(exec.arguments.len(), 1);
    assert_eq!(exec.arguments[0].name.as_deref(), Some("p"));
    assert_eq!(
        exec.arguments[0].value,
        ExecArgumentValue::Expr(Expr::Literal(SqlValue::Int(1)))
    );
}

#[test]
fn unsupported_construct_is_51000() {
    let error = parse_batch("SELECT 1 FROM t FOR XML RAW").unwrap_err();
    assert_eq!(error.number, 51_000);
    assert!(error.message.contains("FOR XML"), "{}", error.message);

    // `MERGE` is supported now.
    let statements =
        parse_batch("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1")
            .expect("MERGE parses");
    assert!(
        matches!(&statements[0], Statement::Merge(merge) if merge.target == "t"),
        "{statements:#?}"
    );

    // `SELECT @variable = …` is supported now: it is its own statement, not a
    // projection comparing the variable.
    let statements = parse_batch("SELECT @x = 1").expect("assignment select parses");
    assert!(
        matches!(&statements[0], Statement::SelectAssign(assign) if assign.targets == ["x"]),
        "{statements:#?}"
    );
}

#[test]
fn nested_join_rewrite_reports_the_real_construct() {
    // The delayed `ON` needs the rewrite; once parenthesized the statement
    // parses, and the table-valued function is rejected by its own name
    // instead of the backtracked syntax error. `x.nodes(…)` is a supported
    // XML factor here, so the rejected call is an ordinary TVF.
    let error = parse_batch(
        "SELECT * FROM a LEFT JOIN b INNER JOIN c ON b.id = c.id ON a.id = b.id \
         CROSS APPLY dbo.tvf(1) t",
    )
    .unwrap_err();
    assert_eq!(error.number, 51_000);
    assert!(
        error.message.contains("table-valued function"),
        "{}",
        error.message
    );
}

#[test]
fn static_method_call_is_named() {
    // `sqlparser` reads `::` as a cast and then fails on the method call with
    // an unrelated token; the adapter lowers the construct to the geography
    // IR instead, so the method name survives to execution.
    let statements =
        parse_batch("SELECT geography::Point(1, 2, 4326).STDistance(geography::Point(1, 2, 4326))")
            .expect("the geography static method call parses");
    let [Statement::Select(query)] = statements.as_slice() else {
        panic!("expected one SELECT, found {statements:#?}");
    };
    let noelle_engine::ir::SetExpr::Select(select) = &query.body else {
        panic!("expected a plain SELECT body, found {:#?}", query.body);
    };
    let [item] = select.projection.as_slice() else {
        panic!("expected one projection, found {:#?}", select.projection);
    };
    let Expr::MethodCall {
        receiver,
        name,
        args,
    } = &item.expr
    else {
        panic!("expected a method call, found {:#?}", item.expr);
    };
    assert_eq!(name, "STDistance");
    assert!(
        matches!(receiver.as_ref(), Expr::GeographyPoint { .. }),
        "expected a geography receiver, found {receiver:#?}"
    );
    assert!(
        matches!(args.as_slice(), [Expr::GeographyPoint { .. }]),
        "expected a geography argument, found {args:#?}"
    );
}

#[test]
fn option_recompile_is_ignored() {
    let statements = parse_batch("SELECT 1 OPTION (RECOMPILE)").unwrap();
    assert_eq!(statements.len(), 1, "{statements:#?}");
    let Statement::Select(query) = &statements[0] else {
        panic!("expected SELECT, found {:?}", statements[0]);
    };
    assert!(query.hints.is_empty());
    let select = query.select().expect("the body is a single select");
    assert_eq!(select.projection.len(), 1);
}
