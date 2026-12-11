use noelle_engine::{Engine, Session};

#[test]
fn throw_raises_its_arguments_and_rethrows_in_a_catch() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");

    let outcome = engine.execute(&mut session, "THROW 50001, 'seed is missing', 3");
    let error = outcome.error.expect("THROW raises");
    assert_eq!(error.number, 50_001);
    assert_eq!(error.class, 16);
    assert_eq!(error.state, 3);
    assert_eq!(error.message, "seed is missing");

    // A bare THROW inside CATCH raises the caught error again.
    let outcome = engine.execute(
        &mut session,
        "BEGIN TRY\n  THROW 50400, 'not found', 1;\nEND TRY\nBEGIN CATCH\n  THROW;\nEND CATCH",
    );
    let error = outcome.error.expect("the rethrow surfaces");
    assert_eq!(error.number, 50_400);
    assert_eq!(error.message, "not found");
}

#[test]
fn a_trigger_may_reuse_a_local_cursor_name_its_caller_holds() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    for sql in [
        "CREATE TABLE dbo.t_cursor (id int PRIMARY KEY, n int)",
        "INSERT INTO dbo.t_cursor VALUES (1, 0), (2, 0)",
        "CREATE TRIGGER tu_t_cursor ON dbo.t_cursor FOR UPDATE AS
         BEGIN
           DECLARE @id int
           DECLARE c_shared CURSOR LOCAL FOR SELECT id FROM inserted
           OPEN c_shared
           FETCH NEXT FROM c_shared INTO @id
           CLOSE c_shared
           DEALLOCATE c_shared
         END",
        "CREATE PROCEDURE dbo.p_cursor AS
         BEGIN
           DECLARE @id int
           DECLARE c_shared CURSOR LOCAL STATIC FOR SELECT id FROM dbo.t_cursor
           OPEN c_shared
           FETCH NEXT FROM c_shared INTO @id
           WHILE @@FETCH_STATUS = 0 BEGIN
             UPDATE dbo.t_cursor SET n = n + 1 WHERE id = @id
             FETCH NEXT FROM c_shared INTO @id
           END
           CLOSE c_shared
           DEALLOCATE c_shared
         END",
        "EXEC dbo.p_cursor",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{sql}: {:?}", outcome.error);
    }
    let outcome = engine.execute(&mut session, "SELECT SUM(n) FROM dbo.t_cursor");
    assert_eq!(
        outcome.result_sets[0].rows[0][0],
        noelle_types::SqlValue::Int(2)
    );
}
