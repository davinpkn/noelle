//! Transaction concurrency: writers run in parallel, and a rollback restores
//! only the objects the transaction wrote.
//!
//! Each statement takes the catalog's write lock, so writers are serialised for
//! the duration of a statement. Transactions do **not** hold a cross-statement
//! gate: the first write keeps a snapshot, and a rollback puts back the tables,
//! views, routines and triggers that transaction touched. Another session's
//! commits to other objects survive that rollback.

use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use noelle_engine::catalog::{Catalog, KeyConstraint, Table, TableColumn};
use noelle_engine::{Engine, Session};
use noelle_types::{SqlType, SqlValue};

fn engine() -> Engine {
    let mut catalog = Catalog::new();
    catalog.ensure_database("demo");
    let database = catalog.database_mut("demo").unwrap();
    database.insert_table(
        Table::new(
            "dbo",
            "accounts",
            vec![
                TableColumn::not_null("id", SqlType::Int),
                TableColumn::not_null("balance", SqlType::Int),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_accounts", ["id"])),
    );
    database.insert_table(
        Table::new(
            "dbo",
            "audit",
            vec![
                TableColumn::not_null("id", SqlType::Int),
                TableColumn::not_null("note", SqlType::Int),
            ],
        )
        .with_primary_key(KeyConstraint::new("PK_audit", ["id"])),
    );
    let engine = Engine::with_catalog(catalog);
    let mut session = Session::new("demo", "sa");
    for sql in [
        "INSERT INTO accounts (id, balance) VALUES (1, 10)",
        "INSERT INTO audit (id, note) VALUES (1, 0)",
    ] {
        let outcome = engine.execute(&mut session, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    engine
}

fn scalar(engine: &Engine, sql: &str) -> SqlValue {
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(&mut session, sql);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.result_sets[0].rows[0][0].clone()
}

fn own_scalar(engine: &Engine, session: &mut Session, sql: &str) -> SqlValue {
    let outcome = engine.execute(session, sql);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.result_sets[0].rows[0][0].clone()
}

/// Runs `sql` on a new session in another thread and reports its first
/// value, or its error number, once it completes.
fn spawn_reader(engine: &Arc<Engine>, sql: &str) -> mpsc::Receiver<Result<SqlValue, u32>> {
    let engine = Arc::clone(engine);
    let sql = sql.to_owned();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut session = Session::new("demo", "sa");
        let outcome = engine.execute(&mut session, &sql);
        let result = match outcome.error {
            Some(error) => Err(error.number),
            None => Ok(outcome.result_sets[0].rows[0][0].clone()),
        };
        sender.send(result).unwrap();
    });
    receiver
}

#[test]
fn a_reader_waits_for_an_uncommitted_row_and_sees_the_commit() {
    let engine = Arc::new(engine());
    let mut writer = Session::new("demo", "sa");
    assert!(engine.execute(&mut writer, "BEGIN TRAN").error.is_none());
    let outcome = engine.execute(&mut writer, "UPDATE accounts SET balance = 99 WHERE id = 1");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let reader = spawn_reader(&engine, "SELECT balance FROM accounts WHERE id = 1");
    assert!(
        reader.recv_timeout(Duration::from_millis(200)).is_err(),
        "READ COMMITTED must not see the uncommitted update"
    );
    assert!(engine.execute(&mut writer, "COMMIT").error.is_none());
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("reader resumes"),
        Ok(SqlValue::Int(99))
    );
}

#[test]
fn a_reader_of_another_row_does_not_wait() {
    let engine = Arc::new(engine());
    let mut writer = Session::new("demo", "sa");
    for sql in [
        "INSERT INTO accounts (id, balance) VALUES (2, 20)",
        "BEGIN TRAN",
        "UPDATE accounts SET balance = 99 WHERE id = 1",
    ] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let reader = spawn_reader(&engine, "SELECT balance FROM accounts WHERE id = 2");
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("no wait"),
        Ok(SqlValue::Int(20))
    );
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
}

#[test]
fn a_reader_waits_for_an_uncommitted_delete_and_a_rollback_restores_it() {
    let engine = Arc::new(engine());
    let mut writer = Session::new("demo", "sa");
    for sql in ["BEGIN TRAN", "DELETE FROM accounts WHERE id = 1"] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let reader = spawn_reader(&engine, "SELECT COUNT(*) FROM accounts WHERE id = 1");
    assert!(reader.recv_timeout(Duration::from_millis(200)).is_err());
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("reader resumes"),
        Ok(SqlValue::Int(1))
    );
}

#[test]
fn read_uncommitted_sees_the_dirty_row() {
    let engine = Arc::new(engine());
    let mut writer = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "UPDATE accounts SET balance = 77 WHERE id = 1",
    ] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let reader = spawn_reader(
        &engine,
        "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; SELECT balance FROM accounts WHERE id = 1",
    );
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("no wait"),
        Ok(SqlValue::Int(77))
    );
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
}

#[test]
fn lock_timeout_fails_the_wait_with_1222() {
    let engine = Arc::new(engine());
    let mut writer = Session::new("demo", "sa");
    for sql in ["BEGIN TRAN", "UPDATE accounts SET balance = 5 WHERE id = 1"] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let reader = spawn_reader(
        &engine,
        "SET LOCK_TIMEOUT 50; SELECT balance FROM accounts WHERE id = 1",
    );
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("times out"),
        Err(1222)
    );
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
}

#[test]
fn a_writer_waits_for_another_writers_row() {
    let engine = Arc::new(engine());
    let mut first = Session::new("demo", "sa");
    for sql in ["BEGIN TRAN", "UPDATE accounts SET balance = 1 WHERE id = 1"] {
        let outcome = engine.execute(&mut first, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let second = spawn_reader(
        &engine,
        "UPDATE accounts SET balance = balance + 1 WHERE id = 1; SELECT balance FROM accounts WHERE id = 1",
    );
    assert!(second.recv_timeout(Duration::from_millis(200)).is_err());
    assert!(engine.execute(&mut first, "COMMIT").error.is_none());
    assert_eq!(
        second
            .recv_timeout(Duration::from_secs(5))
            .expect("second resumes"),
        Ok(SqlValue::Int(2))
    );
}

#[test]
fn transactions_do_not_block_other_writers() {
    let engine = Arc::new(engine());
    let mut first = Session::new("demo", "sa");

    assert!(engine.execute(&mut first, "BEGIN TRAN").error.is_none());
    let outcome = engine.execute(&mut first, "UPDATE accounts SET balance = 100 WHERE id = 1");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // A second session writes a different table while the first transaction is
    // still open, and must not wait for it.
    let second_engine = Arc::clone(&engine);
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut second = Session::new("demo", "sa");
        let outcome = second_engine.execute(&mut second, "UPDATE audit SET note = 7 WHERE id = 1");
        done_tx
            .send(outcome.error.map(|error| (error.number, error.message)))
            .unwrap();
    });

    let completed = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the second writer must not wait for the first transaction");
    assert!(completed.is_none(), "second writer failed: {completed:?}");

    // Rolling the first transaction back restores only the table it wrote.
    assert!(engine.execute(&mut first, "ROLLBACK").error.is_none());
    assert_eq!(
        scalar(&engine, "SELECT balance FROM accounts WHERE id = 1"),
        SqlValue::Int(10)
    );
    assert_eq!(
        scalar(&engine, "SELECT note FROM audit WHERE id = 1"),
        SqlValue::Int(7)
    );
}

#[test]
fn commit_keeps_the_write_and_releases_the_snapshot() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    assert!(
        engine
            .execute(
                &mut session,
                "UPDATE accounts SET balance = 42 WHERE id = 1"
            )
            .error
            .is_none()
    );
    assert!(engine.execute(&mut session, "COMMIT").error.is_none());

    assert_eq!(
        scalar(&engine, "SELECT balance FROM accounts WHERE id = 1"),
        SqlValue::Int(42)
    );
}

#[test]
fn rollback_also_restores_ddl_and_rows_it_created() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.scratch (id int NOT NULL); \
         INSERT INTO accounts (id, balance) VALUES (2, 5)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(engine.execute(&mut session, "ROLLBACK").error.is_none());

    // The table the transaction created is gone again, and the inserted row
    // with it.
    let mut check = Session::new("demo", "sa");
    let outcome = engine.execute(&mut check, "SELECT COUNT(*) FROM dbo.scratch");
    assert_eq!(
        outcome.error.expect("the table was rolled back").number,
        208
    );
    assert_eq!(
        scalar(&engine, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(1)
    );
}

#[test]
fn a_failed_statement_leaves_the_catalog_as_it_was() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");

    // The second insert violates the primary key; the first must not survive.
    let outcome = engine.execute(
        &mut session,
        "INSERT INTO accounts (id, balance) VALUES (2, 5), (1, 6)",
    );
    assert_eq!(outcome.error.expect("duplicate key").number, 2627);
    assert_eq!(
        scalar(&engine, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(1)
    );
}

#[test]
fn a_savepoint_keeps_the_transaction_open() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");
    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO accounts (id, balance) VALUES (2, 20)"
            )
            .error
            .is_none()
    );

    engine.save_transaction(&mut session, "after_two");
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO accounts (id, balance) VALUES (3, 30)"
            )
            .error
            .is_none()
    );

    // Returning to the savepoint drops the third row but keeps the second and
    // leaves the transaction open.
    engine
        .rollback_to_savepoint(&mut session, "after_two")
        .expect("the savepoint exists");
    // The transaction still holds its row lock, so it reads its own rows.
    assert_eq!(
        own_scalar(&engine, &mut session, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(2)
    );
    assert_eq!(session.transaction_count, 1);

    assert!(engine.execute(&mut session, "COMMIT").error.is_none());
    assert_eq!(
        scalar(&engine, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(2)
    );
}

#[test]
fn sql_save_and_rollback_to_a_savepoint() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");
    assert!(engine.execute(&mut session, "BEGIN TRAN").error.is_none());
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO accounts (id, balance) VALUES (4, 40)"
            )
            .error
            .is_none()
    );

    let outcome = engine.execute(&mut session, "SAVE TRANSACTION parity_1");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO accounts (id, balance) VALUES (5, 50)"
            )
            .error
            .is_none()
    );

    let outcome = engine.execute(&mut session, "ROLLBACK TRANSACTION parity_1");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        own_scalar(&engine, &mut session, "SELECT COUNT(*) FROM accounts"),
        SqlValue::Int(2)
    );
    assert!(engine.execute(&mut session, "COMMIT").error.is_none());
}

#[test]
fn a_savepoint_rollback_keeps_another_sessions_commit() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");
    for sql in ["BEGIN TRAN", "SAVE TRANSACTION before_insert"] {
        assert!(engine.execute(&mut session, sql).error.is_none());
    }
    assert!(
        engine
            .execute(
                &mut session,
                "INSERT INTO accounts (id, balance) VALUES (6, 60)"
            )
            .error
            .is_none()
    );

    let mut other = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut other,
        "INSERT INTO accounts (id, balance) VALUES (7, 70)",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    let outcome = engine.execute(&mut session, "ROLLBACK TRANSACTION before_insert");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(engine.execute(&mut session, "COMMIT").error.is_none());
    assert_eq!(
        scalar(&engine, "SELECT COUNT(*) FROM accounts WHERE id IN (6, 7)"),
        SqlValue::Int(1)
    );
    assert_eq!(
        scalar(&engine, "SELECT MAX(id) FROM accounts"),
        SqlValue::Int(7)
    );
}

#[test]
fn crossed_row_updates_pick_one_deadlock_victim() {
    let engine = Arc::new(engine());
    assert!(
        engine
            .execute(
                &mut Session::new("demo", "sa"),
                "CREATE TABLE lockers (id int NOT NULL PRIMARY KEY, v int NOT NULL) \
                 INSERT INTO lockers (id, v) VALUES (1, 0), (2, 0)",
            )
            .error
            .is_none()
    );

    let first_holds = Arc::new((Mutex::new(false), Condvar::new()));
    let second_holds = Arc::new((Mutex::new(false), Condvar::new()));
    let wait = |flag: &(Mutex<bool>, Condvar)| {
        let (lock, ready) = flag;
        let mut held = lock.lock().expect("flag");
        while !*held {
            held = ready.wait(held).expect("flag");
        }
    };
    let set = |flag: &(Mutex<bool>, Condvar)| {
        let (lock, ready) = flag;
        *lock.lock().expect("flag") = true;
        ready.notify_all();
    };

    let run = |own: i32, other: i32, own_flag: Arc<_>, other_flag: Arc<_>| {
        let engine = Arc::clone(&engine);
        thread::spawn(move || {
            let mut session = Session::new("demo", "sa");
            engine.execute(&mut session, "BEGIN TRAN");
            engine.execute(
                &mut session,
                &format!("UPDATE lockers SET v = v + 1 WHERE id = {own}"),
            );
            set(&own_flag);
            wait(&other_flag);
            let outcome = engine.execute(
                &mut session,
                &format!("UPDATE lockers SET v = v + 1 WHERE id = {other}"),
            );
            let number = outcome.error.map(|error| error.number);
            if number.is_some() {
                let _ = engine.execute(&mut session, "ROLLBACK");
            } else {
                let _ = engine.execute(&mut session, "COMMIT");
            }
            number
        })
    };

    let first = run(1, 2, Arc::clone(&first_holds), Arc::clone(&second_holds));
    let second = run(2, 1, Arc::clone(&second_holds), Arc::clone(&first_holds));
    let numbers = [first.join().expect("first"), second.join().expect("second")];
    assert_eq!(
        numbers
            .iter()
            .filter(|number| **number == Some(1205))
            .count(),
        1,
        "{numbers:?}"
    );
}

#[test]
fn nolock_reads_the_dirty_row_without_waiting() {
    let engine = Arc::new(engine());
    let mut writer = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "UPDATE accounts SET balance = 55 WHERE id = 1",
    ] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let reader = spawn_reader(
        &engine,
        "SELECT a.balance FROM accounts a WITH (NOLOCK) WHERE a.id = 1",
    );
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("no wait"),
        Ok(SqlValue::Int(55))
    );
    let reader = spawn_reader(
        &engine,
        "SELECT balance FROM accounts (NOLOCK) WHERE id = 1",
    );
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("no wait"),
        Ok(SqlValue::Int(55))
    );
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
}

#[test]
fn updlock_serialises_two_readers_of_the_same_row() {
    let engine = Arc::new(engine());
    let mut first = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "SELECT balance FROM accounts WITH (UPDLOCK) WHERE id = 1",
    ] {
        let outcome = engine.execute(&mut first, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    // A plain reader is compatible with the update lock.
    let plain = spawn_reader(&engine, "SELECT balance FROM accounts WHERE id = 1");
    assert_eq!(
        plain.recv_timeout(Duration::from_secs(5)).expect("no wait"),
        Ok(SqlValue::Int(10))
    );
    let second = spawn_reader(
        &engine,
        "BEGIN TRAN; SELECT balance FROM accounts WITH (UPDLOCK) WHERE id = 1; COMMIT",
    );
    assert!(second.recv_timeout(Duration::from_millis(200)).is_err());
    assert!(engine.execute(&mut first, "COMMIT").error.is_none());
    assert_eq!(
        second
            .recv_timeout(Duration::from_secs(5))
            .expect("second resumes"),
        Ok(SqlValue::Int(10))
    );
}

#[test]
fn holdlock_on_a_missing_key_blocks_its_insert() {
    let engine = Arc::new(engine());
    let mut first = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "SELECT COUNT(*) FROM accounts WITH (UPDLOCK, HOLDLOCK) WHERE id = 9",
    ] {
        let outcome = engine.execute(&mut first, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let insert = spawn_reader(
        &engine,
        "INSERT INTO accounts (id, balance) VALUES (9, 90); SELECT COUNT(*) FROM accounts WHERE id = 9",
    );
    assert!(insert.recv_timeout(Duration::from_millis(200)).is_err());
    let other_key = spawn_reader(
        &engine,
        "INSERT INTO accounts (id, balance) VALUES (8, 80); SELECT COUNT(*) FROM accounts WHERE id = 8",
    );
    assert_eq!(
        other_key
            .recv_timeout(Duration::from_secs(5))
            .expect("no wait"),
        Ok(SqlValue::Int(1))
    );
    assert!(engine.execute(&mut first, "COMMIT").error.is_none());
    assert_eq!(
        insert
            .recv_timeout(Duration::from_secs(5))
            .expect("insert resumes"),
        Ok(SqlValue::Int(1))
    );
}

#[test]
fn an_exclusive_app_lock_blocks_until_its_transaction_ends() {
    let engine = Arc::new(engine());
    let mut first = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut first,
        "BEGIN TRAN; DECLARE @r int; EXEC @r = sp_getapplock @Resource = 'job:1', @LockMode = 'Exclusive'; SELECT @r",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(0));

    let timed_out = spawn_reader(
        &engine,
        "BEGIN TRAN; DECLARE @r int; EXEC @r = sp_getapplock @Resource = 'job:1', @LockMode = 'Exclusive', @LockTimeout = 0; SELECT @r; ROLLBACK",
    );
    assert_eq!(
        timed_out
            .recv_timeout(Duration::from_secs(5))
            .expect("no wait"),
        Ok(SqlValue::Int(-1))
    );
    let waiter = spawn_reader(
        &engine,
        "BEGIN TRAN; DECLARE @r int; EXEC @r = sp_getapplock @Resource = 'job:1', @LockMode = 'Exclusive'; SELECT @r; COMMIT",
    );
    assert!(waiter.recv_timeout(Duration::from_millis(200)).is_err());
    assert!(engine.execute(&mut first, "COMMIT").error.is_none());
    assert_eq!(
        waiter
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter resumes"),
        Ok(SqlValue::Int(1))
    );
}

#[test]
fn releasing_an_app_lock_that_is_not_held_is_1223() {
    let engine = engine();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "EXEC sp_getapplock @Resource = 'migrations', @LockMode = 'Exclusive', @LockOwner = 'Session'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "EXEC sp_releaseapplock @Resource = 'migrations', @LockOwner = 'Session'",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let outcome = engine.execute(
        &mut session,
        "EXEC sp_releaseapplock @Resource = 'migrations', @LockOwner = 'Session'",
    );
    assert_eq!(outcome.error.map(|error| error.number), Some(1223));
}

#[test]
fn an_uncommitted_alter_table_blocks_readers_of_the_table() {
    let engine = Arc::new(engine());
    let mut holder = Session::new("demo", "sa");
    for sql in ["BEGIN TRAN", "ALTER TABLE accounts ADD note INT NULL"] {
        let outcome = engine.execute(&mut holder, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let reader = spawn_reader(&engine, "SELECT COUNT(*) FROM accounts");
    assert!(reader.recv_timeout(Duration::from_millis(200)).is_err());
    // A schema change blocks NOLOCK readers too.
    let dirty = spawn_reader(&engine, "SELECT COUNT(*) FROM accounts WITH (NOLOCK)");
    assert!(dirty.recv_timeout(Duration::from_millis(200)).is_err());
    let blocked = scalar(
        &engine,
        "SELECT COUNT(*) FROM sys.dm_exec_requests WHERE blocking_session_id IS NOT NULL",
    );
    assert_eq!(blocked, SqlValue::Int(2));
    assert!(engine.execute(&mut holder, "ROLLBACK").error.is_none());
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("reader resumes"),
        Ok(SqlValue::Int(1))
    );
    assert_eq!(
        dirty
            .recv_timeout(Duration::from_secs(5))
            .expect("NOLOCK reader resumes"),
        Ok(SqlValue::Int(1))
    );
}

#[test]
fn a_join_waits_only_for_locked_rows_its_keys_reach() {
    let engine = Arc::new(engine());
    let mut setup = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut setup,
        "DECLARE @i INT = 2;
         WHILE @i <= 100 BEGIN
           INSERT INTO accounts (id, balance) VALUES (@i, @i);
           IF @i <= 40 INSERT INTO audit (id, note) VALUES (@i, @i);
           SET @i = @i + 1;
         END",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut writer = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "UPDATE accounts SET balance = balance WHERE id = 50",
    ] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    let join =
        "SELECT COUNT(*) FROM audit a INNER JOIN accounts c ON c.id = a.note WHERE c.balance >= 0";
    assert_eq!(
        spawn_reader(&engine, join)
            .recv_timeout(Duration::from_secs(5))
            .expect("no audit row reaches the locked account"),
        Ok(SqlValue::Int(39))
    );
    let outcome = engine.execute(&mut setup, "INSERT INTO audit (id, note) VALUES (41, 50)");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let reader = spawn_reader(&engine, join);
    assert!(
        reader.recv_timeout(Duration::from_millis(200)).is_err(),
        "a join that reaches the locked account waits for it"
    );
    assert!(engine.execute(&mut writer, "COMMIT").error.is_none());
    assert_eq!(
        reader
            .recv_timeout(Duration::from_secs(5))
            .expect("reader resumes"),
        Ok(SqlValue::Int(40))
    );
}

#[test]
fn a_join_filters_its_first_table_before_its_keys_reach_a_locked_row() {
    let engine = Arc::new(engine());
    let mut setup = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut setup,
        "DECLARE @i INT = 2;
         WHILE @i <= 100 BEGIN
           INSERT INTO accounts (id, balance) VALUES (@i, @i);
           IF @i <= 40 INSERT INTO audit (id, note) VALUES (@i, @i);
           SET @i = @i + 1;
         END;
         INSERT INTO audit (id, note) VALUES (1000, 50);",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut writer = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "UPDATE accounts SET balance = balance WHERE id = 50",
    ] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    assert_eq!(
        spawn_reader(
            &engine,
            "SELECT COUNT(*) FROM audit a INNER JOIN accounts c ON c.id = a.note \
             WHERE a.id < 1000 AND c.balance >= 0",
        )
        .recv_timeout(Duration::from_secs(5))
        .expect("the audit row that names the locked account is filtered out first"),
        Ok(SqlValue::Int(39))
    );
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
}

#[test]
fn a_join_into_a_small_table_waits_only_for_locked_rows_its_keys_reach() {
    let engine = Arc::new(engine());
    let mut setup = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut setup,
        "INSERT INTO accounts (id, balance) VALUES (2, 2), (3, 3), (50, 50);
         INSERT INTO audit (id, note) VALUES (2, 2), (3, 3);",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut writer = Session::new("demo", "sa");
    for sql in [
        "BEGIN TRAN",
        "UPDATE accounts SET balance = balance WHERE id = 50",
    ] {
        let outcome = engine.execute(&mut writer, sql);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    assert_eq!(
        spawn_reader(
            &engine,
            "SELECT COUNT(*) FROM audit a INNER JOIN accounts c ON c.id = a.note WHERE c.balance >= 0",
        )
        .recv_timeout(Duration::from_secs(5))
        .expect("no audit row reaches the locked account"),
        Ok(SqlValue::Int(2))
    );
    assert!(engine.execute(&mut writer, "ROLLBACK").error.is_none());
}
