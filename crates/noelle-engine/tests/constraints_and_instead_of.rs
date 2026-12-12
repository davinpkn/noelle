//! Acceptance tests for CHECK constraints, ON UPDATE CASCADE, and INSTEAD OF triggers.

use noelle_engine::catalog::Catalog;
use noelle_engine::{BatchOutcome, Engine, EngineError, Session};
use noelle_types::SqlValue;

fn engine() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    Engine::with_catalog(catalog)
}

fn session() -> Session {
    Session::new("demo", "sa")
}

fn exec(engine: &Engine, session: &mut Session, sql: &str) -> BatchOutcome {
    let outcome = engine.execute(session, sql);
    assert!(
        outcome.error.is_none(),
        "batch failed:\n{sql}\nerror: {:?}",
        outcome.error
    );
    outcome
}

fn exec_err(engine: &Engine, session: &mut Session, sql: &str) -> EngineError {
    let outcome = engine.execute(session, sql);
    outcome
        .error
        .unwrap_or_else(|| panic!("expected error for:\n{sql}"))
}

// ---------------------------------------------------------------------------
// CHECK constraints
// ---------------------------------------------------------------------------

#[test]
fn check_constraint_create_table_insert_update_and_null_passes() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.items (
            id int PRIMARY KEY,
            price int CONSTRAINT ck_price_pos CHECK (price > 0),
            discount int CHECK (discount >= 0),
            min_qty int NULL,
            max_qty int NULL,
            CONSTRAINT ck_qty_range CHECK (min_qty <= max_qty)
        )",
    );

    // Valid row passes all CHECK constraints.
    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.items (id, price, discount, min_qty, max_qty)
         VALUES (1, 100, 10, 1, 5)",
    );

    // NULL / UNKNOWN passes CHECK constraints (SQL three-valued logic).
    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.items (id, price, discount, min_qty, max_qty)
         VALUES (2, NULL, NULL, NULL, 5), (3, 50, 0, 10, NULL)",
    );

    // Column-level named CHECK violation on INSERT -> Msg 547.
    let err = exec_err(
        &engine,
        &mut session,
        "INSERT INTO dbo.items (id, price, discount) VALUES (4, 0, 5)",
    );
    assert_eq!(err.number, 547);
    assert!(
        err.message.contains("INSERT")
            && err.message.contains("CHECK constraint \"ck_price_pos\"")
            && err.message.contains("dbo.items")
            && err.message.contains("'price'"),
        "unexpected message: {}",
        err.message
    );

    // Table-level CHECK violation on INSERT -> Msg 547.
    let err = exec_err(
        &engine,
        &mut session,
        "INSERT INTO dbo.items (id, price, discount, min_qty, max_qty)
         VALUES (5, 20, 0, 10, 5)",
    );
    assert_eq!(err.number, 547);
    assert!(
        err.message.contains("INSERT") && err.message.contains("CHECK constraint \"ck_qty_range\""),
        "unexpected message: {}",
        err.message
    );

    // CHECK violation on UPDATE -> Msg 547, row remains unchanged.
    let err = exec_err(
        &engine,
        &mut session,
        "UPDATE dbo.items SET discount = -1 WHERE id = 1",
    );
    assert_eq!(err.number, 547);
    assert!(
        err.message.contains("UPDATE") && err.message.contains("CHECK constraint"),
        "unexpected message: {}",
        err.message
    );

    // UPDATE to NULL passes CHECK.
    exec(
        &engine,
        &mut session,
        "UPDATE dbo.items SET min_qty = NULL WHERE id = 1",
    );

    let rows = exec(
        &engine,
        &mut session,
        "SELECT id, price, discount, min_qty FROM dbo.items ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        rows,
        vec![
            vec![
                SqlValue::Int(1),
                SqlValue::Int(100),
                SqlValue::Int(10),
                SqlValue::Null,
            ],
            vec![
                SqlValue::Int(2),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Null,
            ],
            vec![
                SqlValue::Int(3),
                SqlValue::Int(50),
                SqlValue::Int(0),
                SqlValue::Int(10),
            ],
        ]
    );
}

#[test]
fn check_constraint_alter_table_with_check_and_with_nocheck() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.scores (id int PRIMARY KEY, score int);
         INSERT INTO dbo.scores VALUES (1, -5);",
    );

    // Default (WITH CHECK) validates existing rows and fails with Msg 547.
    let err = exec_err(
        &engine,
        &mut session,
        "ALTER TABLE dbo.scores ADD CONSTRAINT ck_score_nonneg CHECK (score >= 0)",
    );
    assert_eq!(err.number, 547);
    assert!(
        err.message.contains("ALTER TABLE")
            && err.message.contains("CHECK constraint \"ck_score_nonneg\""),
        "unexpected message: {}",
        err.message
    );

    // Explicit WITH CHECK also fails on existing bad row.
    let err = exec_err(
        &engine,
        &mut session,
        "ALTER TABLE dbo.scores WITH CHECK ADD CONSTRAINT ck_score_nonneg CHECK (score >= 0)",
    );
    assert_eq!(err.number, 547);

    // WITH NOCHECK adds the constraint without scanning existing rows...
    exec(
        &engine,
        &mut session,
        "ALTER TABLE dbo.scores WITH NOCHECK ADD CONSTRAINT ck_score_nonneg CHECK (score >= 0)",
    );

    // ...but future INSERTs are enforced!
    let err = exec_err(
        &engine,
        &mut session,
        "INSERT INTO dbo.scores VALUES (2, -1)",
    );
    assert_eq!(err.number, 547);

    // Valid future INSERT succeeds.
    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.scores VALUES (2, 10)",
    );
}

#[test]
fn check_constraint_nocheck_and_check_toggling() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.ages (
            id int PRIMARY KEY,
            age int CONSTRAINT ck_age CHECK (age >= 18)
        )",
    );

    // Disable the named CHECK constraint.
    exec(
        &engine,
        &mut session,
        "ALTER TABLE dbo.ages NOCHECK CONSTRAINT ck_age",
    );
    exec(&engine, &mut session, "INSERT INTO dbo.ages VALUES (1, 10)");

    // Re-enabling WITH CHECK fails because row (1, 10) violates ck_age.
    let err = exec_err(
        &engine,
        &mut session,
        "ALTER TABLE dbo.ages WITH CHECK CHECK CONSTRAINT ck_age",
    );
    assert_eq!(err.number, 547);

    // Re-enabling without WITH CHECK (or WITH NOCHECK) enables enforcement without scanning.
    exec(
        &engine,
        &mut session,
        "ALTER TABLE dbo.ages CHECK CONSTRAINT ck_age",
    );
    let err = exec_err(&engine, &mut session, "INSERT INTO dbo.ages VALUES (2, 12)");
    assert_eq!(err.number, 547);

    // Fix the bad row and WITH CHECK CHECK CONSTRAINT ALL succeeds.
    exec(
        &engine,
        &mut session,
        "UPDATE dbo.ages SET age = 21 WHERE id = 1;
         ALTER TABLE dbo.ages WITH CHECK CHECK CONSTRAINT ALL;",
    );
}

#[test]
fn check_constraint_drop_constraint_and_column_dependency() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.metrics (
            id int PRIMARY KEY,
            val int,
            CONSTRAINT ck_val CHECK (val > 0)
        )",
    );

    // Dropping a column referenced by a CHECK constraint reports Msg 5074.
    let err = exec_err(
        &engine,
        &mut session,
        "ALTER TABLE dbo.metrics DROP COLUMN val",
    );
    assert_eq!(err.number, 5074);

    // Drop the CHECK constraint first, then both bad inserts and DROP COLUMN work.
    exec(
        &engine,
        &mut session,
        "ALTER TABLE dbo.metrics DROP CONSTRAINT ck_val;
         INSERT INTO dbo.metrics VALUES (1, -99);
         ALTER TABLE dbo.metrics DROP COLUMN val;",
    );
}

// ---------------------------------------------------------------------------
// ON UPDATE CASCADE
// ---------------------------------------------------------------------------

#[test]
fn on_update_cascade_propagates_recursively_and_fires_child_triggers() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.orgs (id int PRIMARY KEY, name varchar(30));
         CREATE TABLE dbo.teams (
             id int PRIMARY KEY,
             org_id int REFERENCES dbo.orgs(id) ON UPDATE CASCADE
         );
         CREATE TABLE dbo.members (
             id int PRIMARY KEY,
             team_id int,
             CONSTRAINT fk_members_team FOREIGN KEY (team_id)
                 REFERENCES dbo.teams(id) ON UPDATE CASCADE
         );
         CREATE TABLE dbo.team_log (old_org int, new_org int);",
    );

    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_teams_upd ON dbo.teams AFTER UPDATE AS
         BEGIN
             INSERT INTO dbo.team_log (old_org, new_org)
             SELECT d.org_id, i.org_id FROM deleted d INNER JOIN inserted i ON d.id = i.id
         END",
    );

    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.orgs VALUES (1, 'Acme'), (2, 'Beta');
         INSERT INTO dbo.teams VALUES (10, 1), (20, 2);
         INSERT INTO dbo.members VALUES (100, 10), (101, 10), (102, 20);",
    );

    // Direct parent -> child cascade + child AFTER UPDATE trigger.
    exec(
        &engine,
        &mut session,
        "UPDATE dbo.orgs SET id = 99 WHERE id = 1",
    );

    let teams = exec(
        &engine,
        &mut session,
        "SELECT id, org_id FROM dbo.teams ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        teams,
        vec![
            vec![SqlValue::Int(10), SqlValue::Int(99)],
            vec![SqlValue::Int(20), SqlValue::Int(2)],
        ]
    );

    let log = exec(
        &engine,
        &mut session,
        "SELECT old_org, new_org FROM dbo.team_log",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(log, vec![vec![SqlValue::Int(1), SqlValue::Int(99)]]);

    // Multi-level recursive cascade via ALTER TABLE ADD FOREIGN KEY ... ON UPDATE CASCADE.
    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.tasks (id int PRIMARY KEY, member_id int);
         ALTER TABLE dbo.tasks ADD CONSTRAINT fk_tasks_member
             FOREIGN KEY (member_id) REFERENCES dbo.members(id) ON UPDATE CASCADE;
         INSERT INTO dbo.tasks VALUES (1000, 100);
         UPDATE dbo.teams SET id = 15 WHERE id = 10;
         UPDATE dbo.members SET id = 200 WHERE id = 100;",
    );

    let members = exec(
        &engine,
        &mut session,
        "SELECT id, team_id FROM dbo.members ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        members,
        vec![
            vec![SqlValue::Int(101), SqlValue::Int(15)],
            vec![SqlValue::Int(102), SqlValue::Int(20)],
            vec![SqlValue::Int(200), SqlValue::Int(15)],
        ]
    );

    let tasks = exec(
        &engine,
        &mut session,
        "SELECT id, member_id FROM dbo.tasks ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(tasks, vec![vec![SqlValue::Int(1000), SqlValue::Int(200)]]);
}

#[test]
fn on_update_cascade_simultaneous_key_shift_and_self_reference() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.parents (id int PRIMARY KEY);
         CREATE TABLE dbo.children (
             id int PRIMARY KEY,
             parent_id int REFERENCES dbo.parents(id) ON UPDATE CASCADE
         );
         INSERT INTO dbo.parents VALUES (1), (2);
         INSERT INTO dbo.children VALUES (10, 1), (20, 2);",
    );

    // Shifting 1->2 and 2->3 in one statement updates child 10->2 and child 20->3 without double-shifting.
    exec(&engine, &mut session, "UPDATE dbo.parents SET id = id + 1");

    let children = exec(
        &engine,
        &mut session,
        "SELECT id, parent_id FROM dbo.children ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        children,
        vec![
            vec![SqlValue::Int(10), SqlValue::Int(2)],
            vec![SqlValue::Int(20), SqlValue::Int(3)],
        ]
    );

    // Self-referencing ON UPDATE CASCADE terminates cleanly without infinite recursion.
    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.nodes (
             id int PRIMARY KEY,
             parent_id int NULL REFERENCES dbo.nodes(id) ON UPDATE CASCADE
         );
         INSERT INTO dbo.nodes VALUES (1, NULL);
         INSERT INTO dbo.nodes VALUES (2, 1);
         INSERT INTO dbo.nodes VALUES (3, 2);
         UPDATE dbo.nodes SET id = 10 WHERE id = 1;",
    );

    let nodes = exec(
        &engine,
        &mut session,
        "SELECT id, parent_id FROM dbo.nodes ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        nodes,
        vec![
            vec![SqlValue::Int(2), SqlValue::Int(10)],
            vec![SqlValue::Int(3), SqlValue::Int(2)],
            vec![SqlValue::Int(10), SqlValue::Null],
        ]
    );
}

#[test]
fn on_update_cascade_enforces_child_constraints_and_rolls_back_on_error() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.p (id int PRIMARY KEY);
         CREATE TABLE dbo.c (
             id int PRIMARY KEY,
             p_id int REFERENCES dbo.p(id) ON UPDATE CASCADE,
             CONSTRAINT ck_p_small CHECK (p_id < 100)
         );
         INSERT INTO dbo.p VALUES (1);
         INSERT INTO dbo.c VALUES (10, 1);",
    );

    // Cascading p.id = 200 violates child's CHECK constraint -> Msg 547 and parent update is rolled back!
    let err = exec_err(
        &engine,
        &mut session,
        "UPDATE dbo.p SET id = 200 WHERE id = 1",
    );
    assert_eq!(err.number, 547);

    let p_rows = exec(&engine, &mut session, "SELECT id FROM dbo.p").result_sets[0]
        .rows
        .clone();
    let c_rows = exec(&engine, &mut session, "SELECT id, p_id FROM dbo.c").result_sets[0]
        .rows
        .clone();
    assert_eq!(p_rows, vec![vec![SqlValue::Int(1)]]);
    assert_eq!(c_rows, vec![vec![SqlValue::Int(10), SqlValue::Int(1)]]);
}

#[test]
fn on_update_without_cascade_blocks_key_change_but_allows_other_columns() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.depts (id int PRIMARY KEY, name varchar(20));
         CREATE TABLE dbo.emps (
             id int PRIMARY KEY,
             dept_id int CONSTRAINT fk_emp_dept REFERENCES dbo.depts(id)
         );
         INSERT INTO dbo.depts VALUES (1, 'Eng');
         INSERT INTO dbo.emps VALUES (10, 1);",
    );

    // Updating non-key column is allowed.
    exec(
        &engine,
        &mut session,
        "UPDATE dbo.depts SET name = 'Platform' WHERE id = 1",
    );

    // Updating referenced key without ON UPDATE CASCADE fails with Msg 547.
    let err = exec_err(
        &engine,
        &mut session,
        "UPDATE dbo.depts SET id = 2 WHERE id = 1",
    );
    assert_eq!(err.number, 547);
}

// ---------------------------------------------------------------------------
// INSTEAD OF triggers (tables and views)
// ---------------------------------------------------------------------------

#[test]
fn instead_of_insert_returns_its_output_rows() {
    // TypeORM captures a generated key with `DECLARE @keys TABLE (…);
    // INSERT … OUTPUT INSERTED.id INTO @keys …; SELECT * FROM @keys`. An
    // INSTEAD OF trigger still has to fill the variable from the statement's
    // own rows, or the caller sees no key at all.
    let engine = engine();
    let mut session = session();
    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.contacts (id numeric(9,0) IDENTITY(1,1) NOT NULL, name varchar(30) NOT NULL);
         CREATE TABLE dbo.contacts_log (name varchar(30) NOT NULL);",
    );
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_contacts_ins ON dbo.contacts INSTEAD OF INSERT AS
         BEGIN
             INSERT INTO dbo.contacts_log (name) SELECT name FROM inserted;
             INSERT INTO dbo.contacts (name) SELECT name FROM inserted;
         END",
    );

    let outcome = exec(
        &engine,
        &mut session,
        "DECLARE @keys TABLE (id numeric(9,0));
         INSERT INTO dbo.contacts (name) OUTPUT INSERTED.id INTO @keys VALUES ('ada');
         SELECT id FROM @keys",
    );
    assert_eq!(outcome.result_sets.len(), 1);
    assert_eq!(outcome.result_sets[0].rows.len(), 1);
    assert!(
        matches!(outcome.result_sets[0].rows[0][0], SqlValue::Decimal(_)),
        "the attempted identity value comes back, got {:?}",
        outcome.result_sets[0].rows[0][0]
    );
    // The trigger itself still wrote both rows once.
    let outcome = exec(
        &engine,
        &mut session,
        "SELECT (SELECT COUNT(*) FROM dbo.contacts), (SELECT COUNT(*) FROM dbo.contacts_log)",
    );
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    assert_eq!(outcome.result_sets[0].rows[0][1], SqlValue::Int(1));
}

#[test]
fn instead_of_triggers_on_table_insert_update_delete_and_self_reinsert() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.accounts (
             id int PRIMARY KEY,
             name varchar(30) NOT NULL,
             deleted_flag int NOT NULL DEFAULT 0
         );
         CREATE TABLE dbo.audit (action varchar(20), row_id int, info varchar(30));",
    );

    // INSTEAD OF INSERT normalizes NULL name and re-inserts into dbo.accounts without infinite recursion.
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_acc_ins ON dbo.accounts INSTEAD OF INSERT AS
         BEGIN
             INSERT INTO dbo.accounts (id, name, deleted_flag)
             SELECT id, ISNULL(name, 'anonymous'), 0 FROM inserted;
         END",
    );

    // INSTEAD OF UPDATE logs the change and applies a modified update.
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_acc_upd ON dbo.accounts INSTEAD OF UPDATE AS
         BEGIN
             IF UPDATE(name)
             BEGIN
                 INSERT INTO dbo.audit (action, row_id, info)
                 SELECT 'upd', i.id, i.name FROM inserted i;
                 UPDATE dbo.accounts SET name = 'updated:' + i.name
                 FROM inserted i WHERE dbo.accounts.id = i.id;
             END
             ELSE
             BEGIN
                 UPDATE dbo.accounts SET deleted_flag = i.deleted_flag
                 FROM inserted i WHERE dbo.accounts.id = i.id;
             END
         END",
    );

    // INSTEAD OF DELETE performs a soft delete instead of removing the row.
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_acc_del ON dbo.accounts INSTEAD OF DELETE AS
         BEGIN
             INSERT INTO dbo.audit (action, row_id, info)
             SELECT 'soft_del', id, name FROM deleted;
             UPDATE dbo.accounts SET deleted_flag = 1
             WHERE id IN (SELECT id FROM deleted);
         END",
    );

    // Inserting NULL into NOT NULL column is intercepted by INSTEAD OF INSERT before constraint checks.
    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.accounts (id, name) VALUES (1, NULL), (2, 'alice')",
    );
    exec(
        &engine,
        &mut session,
        "UPDATE dbo.accounts SET name = 'bob' WHERE id = 2",
    );
    exec(
        &engine,
        &mut session,
        "DELETE FROM dbo.accounts WHERE id = 1",
    );

    let accounts = exec(
        &engine,
        &mut session,
        "SELECT id, name, deleted_flag FROM dbo.accounts ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        accounts,
        vec![
            vec![
                SqlValue::Int(1),
                SqlValue::String("anonymous".to_owned()),
                SqlValue::Int(1),
            ],
            vec![
                SqlValue::Int(2),
                SqlValue::String("updated:bob".to_owned()),
                SqlValue::Int(0),
            ],
        ]
    );

    let audit = exec(
        &engine,
        &mut session,
        "SELECT action, row_id, info FROM dbo.audit ORDER BY row_id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        audit,
        vec![
            vec![
                SqlValue::String("soft_del".to_owned()),
                SqlValue::Int(1),
                SqlValue::String("anonymous".to_owned()),
            ],
            vec![
                SqlValue::String("upd".to_owned()),
                SqlValue::Int(2),
                SqlValue::String("bob".to_owned()),
            ],
        ]
    );
}

#[test]
fn instead_of_triggers_on_view_insert_update_delete() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.people (id int PRIMARY KEY, full_name varchar(40));
         CREATE TABLE dbo.emails (person_id int PRIMARY KEY, email varchar(50));
         CREATE VIEW dbo.v_contacts AS
             SELECT p.id, p.full_name, e.email
             FROM dbo.people p
             INNER JOIN dbo.emails e ON e.person_id = p.id;",
    );

    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_v_contacts_ins ON dbo.v_contacts INSTEAD OF INSERT AS
         BEGIN
             INSERT INTO dbo.people (id, full_name) SELECT id, full_name FROM inserted;
             INSERT INTO dbo.emails (person_id, email) SELECT id, email FROM inserted;
         END",
    );

    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_v_contacts_upd ON dbo.v_contacts INSTEAD OF UPDATE AS
         BEGIN
             UPDATE dbo.people SET full_name = i.full_name
             FROM inserted i WHERE dbo.people.id = i.id;
             UPDATE dbo.emails SET email = i.email
             FROM inserted i WHERE dbo.emails.person_id = i.id;
         END",
    );

    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_v_contacts_del ON dbo.v_contacts INSTEAD OF DELETE AS
         BEGIN
             DELETE FROM dbo.emails WHERE person_id IN (SELECT id FROM deleted);
             DELETE FROM dbo.people WHERE id IN (SELECT id FROM deleted);
         END",
    );

    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.v_contacts (id, full_name, email)
         VALUES (1, 'Ada Lovelace', 'ada@example.com'), (2, 'Grace Hopper', 'grace@example.com');
         UPDATE dbo.v_contacts SET email = 'ada@math.org' WHERE id = 1;
         DELETE FROM dbo.v_contacts WHERE id = 2;",
    );

    let view_rows = exec(
        &engine,
        &mut session,
        "SELECT id, full_name, email FROM dbo.v_contacts ORDER BY id",
    )
    .result_sets[0]
        .rows
        .clone();
    assert_eq!(
        view_rows,
        vec![vec![
            SqlValue::Int(1),
            SqlValue::String("Ada Lovelace".to_owned()),
            SqlValue::String("ada@math.org".to_owned()),
        ]]
    );
}

#[test]
fn disabled_instead_of_trigger_falls_back_to_base_dml() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.notes (id int PRIMARY KEY, body varchar(30));",
    );
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_notes_io ON dbo.notes INSTEAD OF INSERT AS
         BEGIN
             SET NOCOUNT ON
         END",
    );

    // Enabled: base insert is skipped.
    exec(
        &engine,
        &mut session,
        "INSERT INTO dbo.notes VALUES (1, 'skipped')",
    );
    assert!(
        exec(&engine, &mut session, "SELECT id FROM dbo.notes").result_sets[0]
            .rows
            .is_empty()
    );

    // Disabled: normal base insert lands.
    exec(
        &engine,
        &mut session,
        "DISABLE TRIGGER trg_notes_io ON dbo.notes;
         INSERT INTO dbo.notes VALUES (2, 'landed');",
    );
    assert_eq!(
        exec(&engine, &mut session, "SELECT id, body FROM dbo.notes").result_sets[0].rows,
        vec![vec![
            SqlValue::Int(2),
            SqlValue::String("landed".to_owned())
        ]]
    );
}

// ---------------------------------------------------------------------------
// Review regressions: joined INSTEAD OF DML, NOCHECK ALL, trigger uniqueness
// ---------------------------------------------------------------------------

#[test]
fn instead_of_update_from_source_uses_the_joined_value() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.base (id int PRIMARY KEY, v int);
         CREATE TABLE dbo.src (id int PRIMARY KEY, v int);
         CREATE TABLE dbo.audit (id int, v int);
         INSERT INTO dbo.base VALUES (1, 10);
         INSERT INTO dbo.src VALUES (1, 99);
         CREATE VIEW dbo.vb AS SELECT id, v FROM dbo.base;",
    );
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_vb_upd ON dbo.vb INSTEAD OF UPDATE AS
         BEGIN
             INSERT INTO dbo.audit SELECT id, v FROM inserted;
         END",
    );

    exec(
        &engine,
        &mut session,
        "UPDATE vb SET v = s.v
         FROM dbo.vb vb JOIN dbo.src s ON s.id = vb.id",
    );

    // The old bug resolved s.v to vb.v and logged 10.
    assert_eq!(
        exec(&engine, &mut session, "SELECT id, v FROM dbo.audit").result_sets[0].rows,
        vec![vec![SqlValue::Int(1), SqlValue::Int(99)]]
    );
    // INSTEAD OF still skips the base update.
    assert_eq!(
        exec(&engine, &mut session, "SELECT v FROM dbo.base WHERE id = 1").result_sets[0].rows,
        vec![vec![SqlValue::Int(10)]]
    );
}

#[test]
fn instead_of_delete_from_join_deletes_only_the_matched_rows() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.base (id int PRIMARY KEY, v int);
         CREATE TABLE dbo.filter (id int PRIMARY KEY);
         INSERT INTO dbo.base VALUES (1, 10), (2, 20), (3, 30);
         INSERT INTO dbo.filter VALUES (1);
         CREATE VIEW dbo.vb AS SELECT id, v FROM dbo.base;",
    );
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_vb_del ON dbo.vb INSTEAD OF DELETE AS
         BEGIN
             DELETE FROM dbo.base WHERE id IN (SELECT id FROM deleted);
         END",
    );

    exec(
        &engine,
        &mut session,
        "DELETE vb FROM dbo.vb vb JOIN dbo.filter f ON f.id = vb.id",
    );

    // The old bug dropped the join and reported every base row as deleted.
    assert_eq!(
        exec(&engine, &mut session, "SELECT id FROM dbo.base ORDER BY id").result_sets[0].rows,
        vec![vec![SqlValue::Int(2)], vec![SqlValue::Int(3)]]
    );
}

#[test]
fn nocheck_all_does_not_disable_a_constraint_added_later() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.n (id int PRIMARY KEY, a int);
         ALTER TABLE dbo.n NOCHECK CONSTRAINT ALL;
         INSERT INTO dbo.n VALUES (0, -1);",
    );

    // WITH CHECK ADD must scan the existing bad row and fail.
    let err = exec_err(
        &engine,
        &mut session,
        "ALTER TABLE dbo.n WITH CHECK ADD CONSTRAINT ck_n CHECK (a > 0)",
    );
    assert_eq!(err.number, 547);

    // ADD with NOCHECK keeps the row but must still enforce new writes.
    exec(
        &engine,
        &mut session,
        "ALTER TABLE dbo.n WITH NOCHECK ADD CONSTRAINT ck_n CHECK (a > 0)",
    );
    let err = exec_err(&engine, &mut session, "INSERT INTO dbo.n VALUES (1, -2)");
    assert_eq!(err.number, 547);
    exec(&engine, &mut session, "INSERT INTO dbo.n VALUES (2, 3)");
}

#[test]
fn with_check_check_constraint_validates_after_nocheck_all() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.u (
             id int PRIMARY KEY,
             a int CONSTRAINT ck_u CHECK (a > 0)
         );
         ALTER TABLE dbo.u NOCHECK CONSTRAINT ALL;
         INSERT INTO dbo.u VALUES (1, -1);",
    );

    let err = exec_err(
        &engine,
        &mut session,
        "ALTER TABLE dbo.u WITH CHECK CHECK CONSTRAINT ck_u",
    );
    assert_eq!(err.number, 547);
}

#[test]
fn a_second_instead_of_trigger_for_the_same_event_reports_2111() {
    let engine = engine();
    let mut session = session();

    exec(
        &engine,
        &mut session,
        "CREATE TABLE dbo.dup (id int PRIMARY KEY);",
    );
    exec(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_dup_1 ON dbo.dup INSTEAD OF INSERT AS
         BEGIN
             SET NOCOUNT ON
         END",
    );
    let err = exec_err(
        &engine,
        &mut session,
        "CREATE TRIGGER trg_dup_2 ON dbo.dup INSTEAD OF INSERT AS
         BEGIN
             SET NOCOUNT ON
         END",
    );
    assert_eq!(err.number, 2111);
}
