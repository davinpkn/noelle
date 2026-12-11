//! A trigger that calls a helper function and reads its own table.
//!
//! Application `AFTER INSERT` triggers insert into a log table with a
//! `VALUES` list that calls `dbo.helper_now()`, and check for a duplicate
//! key with an `IF EXISTS` over the table they are attached to. The nested
//! `INSERT` runs inside the catalog write lock, so resolving the function must
//! not take a read lock.

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;
use rust_decimal::Decimal;

fn engine_with_trigger() -> (Engine, Session) {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.settings (company_code char(4) NULL, use_display_name char(1) NULL)
INSERT INTO dbo.settings VALUES ('ACME', 'Y')
CREATE TABLE dbo.staff (
    employee_id numeric(18) NOT NULL,
    name varchar(50) NOT NULL,
    tax_id numeric(11) NULL,
    terminated_at datetime NULL
)
CREATE TABLE dbo.staff_log (change_kind char(1) NOT NULL, employee_id numeric(18) NULL)
CREATE TABLE dbo.directory_entry (
    id numeric(18) NULL,
    name varchar(50) NULL,
    nickname varchar(20) NULL,
    badge varchar(30) NULL,
    tax_id varchar(11) NULL,
    status int NULL
)
GO
CREATE FUNCTION dbo.helper_now() RETURNS DATETIME AS BEGIN RETURN GETDATE() END
GO
CREATE TRIGGER ti_staff ON staff AFTER INSERT AS
BEGIN
    DECLARE @use_display_name CHAR(1)
    DECLARE @employee_id numeric(18), @name varchar(50), @tax_id numeric(11),
        @terminated_at datetime
    DECLARE @message VARCHAR(200)

    SELECT @use_display_name = use_display_name FROM settings WITH (NOLOCK)

    IF EXISTS ( SELECT * FROM inserted ins WHERE ins.name IS NULL ) BEGIN
        RAISERROR('The name field is required.', 16, 1)
        RETURN
    END

    DECLARE c_staff CURSOR LOCAL FOR
        SELECT employee_id, name, tax_id, terminated_at FROM inserted
    OPEN c_staff
    FETCH NEXT FROM c_staff INTO @employee_id, @name, @tax_id, @terminated_at
    WHILE @@FETCH_STATUS = 0 BEGIN
        IF @tax_id IS NOT NULL AND @terminated_at IS NULL BEGIN
            IF EXISTS ( SELECT 1 FROM staff
                        WHERE tax_id = @tax_id
                          AND terminated_at IS NULL
                          AND employee_id <> @employee_id ) BEGIN
                SET @message = 'Tax id ' + CONVERT(VARCHAR(11), @tax_id) + ' is already registered.'
                RAISERROR(@message, 16, 1)
                RETURN
            END
        END

        BEGIN TRY
            INSERT INTO directory_entry (id, name, nickname, badge, tax_id, status)
            VALUES (@employee_id, @name,
                    CASE WHEN @use_display_name = 'Y' THEN @name ELSE NULL END,
                    NULL,
                    RIGHT('00000000000' + CONVERT(VARCHAR(11), @tax_id), 11),
                    ( CASE WHEN @terminated_at IS NULL
                             OR @terminated_at > CONVERT(DATETIME, CONVERT(DATE, dbo.helper_now()))
                           THEN 0 ELSE 3 END ))
        END TRY BEGIN CATCH END CATCH

        INSERT INTO staff_log (change_kind, employee_id)
            VALUES ('I', @employee_id)
        FETCH NEXT FROM c_staff INTO @employee_id, @name, @tax_id, @terminated_at
    END
    CLOSE c_staff
    DEALLOCATE c_staff
END
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    (engine, session)
}

#[test]
fn nested_dml_in_a_trigger_calls_a_scalar_function() {
    let (engine, mut session) = engine_with_trigger();
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.staff (employee_id, name, tax_id, terminated_at) \
         VALUES (1, 'ada', 123, NULL)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT id, name, nickname, tax_id, status FROM dbo.directory_entry",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let row = &outcome.result_sets[0].rows[0];
    assert_eq!(row[1], SqlValue::String("ada".to_owned()));
    assert_eq!(row[2], SqlValue::String("ada".to_owned()));
    assert_eq!(row[3], SqlValue::String("00000000123".to_owned()));
    assert_eq!(row[4], SqlValue::Int(0));

    let outcome = engine.execute(
        &mut session,
        "SELECT change_kind, employee_id FROM dbo.staff_log",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![vec![
            SqlValue::String("I".to_owned()),
            SqlValue::Decimal(Decimal::from(1)),
        ]]
    );
}

#[test]
fn second_row_with_the_same_open_tax_id_is_refused() {
    let (engine, mut session) = engine_with_trigger();
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO dbo.staff (employee_id, name, tax_id, terminated_at) \
         VALUES (1, 'ada', 123, NULL); \
         INSERT INTO dbo.staff (employee_id, name, tax_id, terminated_at) \
         VALUES (2, 'grace', 123, NULL)",
    );
    let error = outcome.error.expect("the duplicate tax id is refused");
    assert_eq!(error.number, 50_000);
    assert!(error.message.contains("Tax id"), "{}", error.message);

    // `RAISERROR` alone does not undo the statement; a trigger that wants the
    // row gone must `ROLLBACK TRANSACTION`. SQL Server keeps both rows here,
    // as the application's clockin-approval trigger relies on.
    let outcome = engine.execute(&mut session, "SELECT employee_id FROM dbo.staff");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.result_sets[0].rows,
        vec![
            vec![SqlValue::Decimal(Decimal::from(1))],
            vec![SqlValue::Decimal(Decimal::from(2))],
        ]
    );
}

#[test]
fn trigger_update_with_the_helper_function_does_not_deadlock() {
    // `UPDATE … SET changed_at = dbo.helper_now()` runs inside the
    // trigger's own write statement, so the function lookup has to come from
    // the statement's database rather than a fresh catalog lock.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.staff (
    employee_id numeric(18) NOT NULL,
    changed_at datetime NULL
)
CREATE TABLE dbo.staff_assignment (
    id bigint NOT NULL,
    employee_id numeric(18) NOT NULL
)
CREATE TABLE dbo.staff_assignment_log (
    assignment_id bigint NOT NULL,
    changed_at datetime NULL
)
GO
CREATE FUNCTION dbo.helper_now() RETURNS DATETIME AS BEGIN RETURN GETDATE() END
GO
CREATE TRIGGER ti_staff_assignment ON staff_assignment AFTER INSERT AS
BEGIN
    DECLARE @employee_id NUMERIC(18), @assignment_id BIGINT
    DECLARE c_staff CURSOR LOCAL FOR SELECT ins.employee_id, ins.id FROM inserted ins
    OPEN c_staff
    FETCH NEXT FROM c_staff INTO @employee_id, @assignment_id
    WHILE @@FETCH_STATUS = 0 BEGIN
        UPDATE staff
        SET changed_at = dbo.helper_now()
        WHERE employee_id = @employee_id
        INSERT INTO staff_assignment_log (assignment_id, changed_at)
            VALUES (@assignment_id, dbo.helper_now())
        FETCH NEXT FROM c_staff INTO @employee_id, @assignment_id
    END
    CLOSE c_staff
    DEALLOCATE c_staff
END
GO
INSERT INTO dbo.staff (employee_id) VALUES (7)
INSERT INTO dbo.staff_assignment (id, employee_id) VALUES (100, 7)
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(
        &mut session,
        "SELECT changed_at FROM dbo.staff WHERE employee_id = 7",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(matches!(
        outcome.result_sets[0].rows[0][0],
        SqlValue::DateTime(_)
    ));
}

#[test]
fn a_trigger_cursor_does_not_leak_between_firings() {
    // `DECLARE c_ins CURSOR LOCAL` inside a trigger belongs to one firing.
    // Two inserts must not collide on the name, even when the first firing
    // returns before `DEALLOCATE`.
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        r"
CREATE TABLE dbo.subject (id int NOT NULL, flag char(1) NULL)
CREATE TABLE dbo.audit (id int NOT NULL)
GO
CREATE TRIGGER trg_subject ON dbo.subject AFTER INSERT AS
BEGIN
    DECLARE @id int
    DECLARE c_ins CURSOR LOCAL FOR SELECT id FROM inserted
    OPEN c_ins
    FETCH NEXT FROM c_ins INTO @id
    WHILE @@FETCH_STATUS = 0 BEGIN
        IF (SELECT flag FROM dbo.subject WHERE id = @id) = 'X' BEGIN
            RETURN
        END
        INSERT INTO dbo.audit (id) VALUES (@id)
        FETCH NEXT FROM c_ins INTO @id
    END
    CLOSE c_ins
    DEALLOCATE c_ins
END
GO
INSERT INTO dbo.subject (id, flag) VALUES (1, 'X')
INSERT INTO dbo.subject (id, flag) VALUES (2, 'N')
",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "SELECT id FROM dbo.audit");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows, vec![vec![SqlValue::Int(2)]]);
}
