//! Integration tests for `SNAPSHOT` and `READ_COMMITTED_SNAPSHOT` isolation.

use std::sync::{Arc, Barrier};
use std::thread;

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;

fn setup() -> Arc<Engine> {
    let engine = Arc::new(Engine::new());
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "CREATE TABLE dbo.accounts (
             id INT PRIMARY KEY,
             balance INT NOT NULL
         );
         INSERT INTO dbo.accounts (id, balance) VALUES (1, 100), (2, 200);",
    );
    assert!(outcome.error.is_none(), "setup failed: {:?}", outcome.error);
    engine
}

#[test]
fn mixed_changes_replay_in_order_on_commit_and_rollback() {
    let engine = setup();
    let mut session = Session::new("demo", "sa");
    let changes = "UPDATE accounts SET balance = balance + 1;
        DELETE FROM accounts WHERE id = 1;
        INSERT INTO accounts VALUES (1, 400), (3, 300);
        UPDATE accounts SET balance = balance + 2 WHERE id = 1;";
    for (end, balances) in [
        ("ROLLBACK", vec![100, 200]),
        ("COMMIT", vec![402, 201, 300]),
    ] {
        let result = engine.execute(&mut session, &format!("BEGIN TRAN; {changes} {end};"));
        assert!(result.error.is_none(), "{:?}", result.error);
        let result = engine.execute(
            &mut session,
            "ALTER DATABASE demo SET READ_COMMITTED_SNAPSHOT ON;
             SELECT balance FROM accounts ORDER BY id;",
        );
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(
            result.result_sets[0].rows,
            balances
                .into_iter()
                .map(|n| vec![SqlValue::Int(n)])
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn rcsi_reader_sees_committed_version_without_blocking_on_uncommitted_writer() {
    let engine = setup();
    let mut admin = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut admin,
                "ALTER DATABASE demo SET READ_COMMITTED_SNAPSHOT ON",
            )
            .error
            .is_none()
    );

    let mut writer = Session::new("demo", "writer");
    let mut reader = Session::new("demo", "reader");
    assert!(
        engine
            .execute(&mut reader, "SET LOCK_TIMEOUT 50")
            .error
            .is_none()
    );

    // Writer opens a transaction and updates id = 1 without committing.
    assert!(
        engine
            .execute(
                &mut writer,
                "BEGIN TRAN; UPDATE dbo.accounts SET balance = 999 WHERE id = 1;",
            )
            .error
            .is_none()
    );

    // Reader under RCSI must NOT block and must see the pre-write committed balance (100).
    let read_before = engine.execute(&mut reader, "SELECT balance FROM dbo.accounts WHERE id = 1");
    assert!(
        read_before.error.is_none(),
        "RCSI reader blocked or failed: {:?}",
        read_before.error
    );
    assert_eq!(
        read_before.result_sets[0].rows,
        vec![vec![SqlValue::Int(100)]]
    );

    // Writer sees its own uncommitted write.
    let writer_own = engine.execute(&mut writer, "SELECT balance FROM dbo.accounts WHERE id = 1");
    assert_eq!(
        writer_own.result_sets[0].rows,
        vec![vec![SqlValue::Int(999)]]
    );

    // Once writer commits, reader's next statement sees the new committed value (999).
    assert!(engine.execute(&mut writer, "COMMIT TRAN;").error.is_none());
    let read_after = engine.execute(&mut reader, "SELECT balance FROM dbo.accounts WHERE id = 1");
    assert!(read_after.error.is_none());
    assert_eq!(
        read_after.result_sets[0].rows,
        vec![vec![SqlValue::Int(999)]]
    );
}

#[test]
fn rcsi_off_restores_lock_based_blocking() {
    let engine = setup();
    let mut admin = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut admin,
                "ALTER DATABASE demo SET READ_COMMITTED_SNAPSHOT ON;
                 ALTER DATABASE demo SET READ_COMMITTED_SNAPSHOT OFF;",
            )
            .error
            .is_none()
    );

    let mut writer = Session::new("demo", "writer");
    let mut reader = Session::new("demo", "reader");
    engine.execute(&mut reader, "SET LOCK_TIMEOUT 30");
    engine.execute(
        &mut writer,
        "BEGIN TRAN; UPDATE dbo.accounts SET balance = 500 WHERE id = 1;",
    );

    let err = engine
        .execute(&mut reader, "SELECT balance FROM dbo.accounts WHERE id = 1")
        .error
        .expect("with RCSI OFF, reader must wait and hit LOCK_TIMEOUT 1222");
    assert_eq!(err.number, 1222);

    engine.execute(&mut writer, "ROLLBACK TRAN;");
}

#[test]
fn snapshot_isolation_requires_allow_snapshot_isolation_on() {
    let engine = setup();
    let mut s = Session::new("demo", "user1");
    assert!(
        engine
            .execute(&mut s, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;")
            .error
            .is_none()
    );

    let err = engine
        .execute(&mut s, "SELECT balance FROM dbo.accounts WHERE id = 1")
        .error
        .expect("SNAPSHOT without ALLOW_SNAPSHOT_ISOLATION must raise 3952");
    assert_eq!(err.number, 3952, "unexpected error: {err}");

    let mut admin = Session::new("demo", "sa");
    assert!(
        engine
            .execute(
                &mut admin,
                "ALTER DATABASE demo SET ALLOW_SNAPSHOT_ISOLATION ON",
            )
            .error
            .is_none()
    );

    let ok = engine.execute(&mut s, "SELECT balance FROM dbo.accounts WHERE id = 1");
    assert!(
        ok.error.is_none(),
        "expected success after enabling: {:?}",
        ok.error
    );
    assert_eq!(ok.result_sets[0].rows, vec![vec![SqlValue::Int(100)]]);
}

#[test]
fn snapshot_isolation_keeps_consistent_transaction_start_view_without_blocking() {
    let engine = setup();
    let mut admin = Session::new("demo", "sa");
    engine.execute(
        &mut admin,
        "ALTER DATABASE demo SET ALLOW_SNAPSHOT_ISOLATION ON",
    );

    let mut snap = Session::new("demo", "snap");
    let mut writer = Session::new("demo", "writer");
    engine.execute(&mut snap, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;");
    engine.execute(&mut snap, "SET LOCK_TIMEOUT 50;");
    engine.execute(&mut snap, "BEGIN TRAN;");

    // Initial read under SNAPSHOT.
    let first = engine.execute(&mut snap, "SELECT balance FROM dbo.accounts WHERE id = 1");
    assert_eq!(first.result_sets[0].rows, vec![vec![SqlValue::Int(100)]]);

    // Concurrent writer commits an update to id = 1.
    assert!(
        engine
            .execute(
                &mut writer,
                "UPDATE dbo.accounts SET balance = 777 WHERE id = 1;",
            )
            .error
            .is_none()
    );

    // Concurrent writer also opens an uncommitted update on id = 2.
    assert!(
        engine
            .execute(
                &mut writer,
                "BEGIN TRAN; UPDATE dbo.accounts SET balance = 888 WHERE id = 2;",
            )
            .error
            .is_none()
    );

    // SNAPSHOT transaction still sees 100 for id = 1 AND does not block on id = 2 (sees 200).
    let second = engine.execute(
        &mut snap,
        "SELECT id, balance FROM dbo.accounts ORDER BY id",
    );
    assert!(
        second.error.is_none(),
        "snapshot read failed: {:?}",
        second.error
    );
    assert_eq!(
        second.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(100)],
            vec![SqlValue::Int(2), SqlValue::Int(200)],
        ]
    );

    // SNAPSHOT transaction can insert/update disjoint rows and see its own writes.
    assert!(
        engine
            .execute(
                &mut snap,
                "INSERT INTO dbo.accounts (id, balance) VALUES (3, 300);",
            )
            .error
            .is_none()
    );
    let own = engine.execute(
        &mut snap,
        "SELECT id, balance FROM dbo.accounts ORDER BY id",
    );
    assert_eq!(
        own.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(100)],
            vec![SqlValue::Int(2), SqlValue::Int(200)],
            vec![SqlValue::Int(3), SqlValue::Int(300)],
        ]
    );

    assert!(engine.execute(&mut snap, "COMMIT TRAN;").error.is_none());
    assert!(
        engine
            .execute(&mut writer, "ROLLBACK TRAN;")
            .error
            .is_none()
    );

    // A new SNAPSHOT transaction now sees both writer's committed id=1 and snap's committed id=3.
    let after = engine.execute(
        &mut snap,
        "SELECT id, balance FROM dbo.accounts ORDER BY id",
    );
    assert_eq!(
        after.result_sets[0].rows,
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(777)],
            vec![SqlValue::Int(2), SqlValue::Int(200)],
            vec![SqlValue::Int(3), SqlValue::Int(300)],
        ]
    );
}

#[test]
fn snapshot_isolation_update_and_delete_conflicts_raise_3960() {
    let engine = setup();
    let mut admin = Session::new("demo", "sa");
    engine.execute(
        &mut admin,
        "ALTER DATABASE demo SET ALLOW_SNAPSHOT_ISOLATION ON",
    );

    // Case 1: Committed update after snapshot start -> UPDATE raises 3960.
    let mut snap = Session::new("demo", "snap");
    let mut writer = Session::new("demo", "writer");
    engine.execute(
        &mut snap,
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRAN;",
    );
    engine.execute(
        &mut writer,
        "UPDATE dbo.accounts SET balance = 150 WHERE id = 1;",
    );

    let err = engine
        .execute(
            &mut snap,
            "UPDATE dbo.accounts SET balance = 250 WHERE id = 1;",
        )
        .error
        .expect("update conflict under SNAPSHOT must raise Msg 3960");
    assert_eq!(err.number, 3960, "unexpected error: {err}");
    assert_eq!(snap.transaction_count, 0, "3960 aborts the transaction");

    // Case 2: Committed update changes filtered column -> UPDATE matching snapshot value still raises 3960.
    engine.execute(&mut snap, "BEGIN TRAN;");
    engine.execute(
        &mut writer,
        "UPDATE dbo.accounts SET balance = 160 WHERE id = 1;",
    );
    let err = engine
        .execute(
            &mut snap,
            "UPDATE dbo.accounts SET balance = 999 WHERE balance = 150;",
        )
        .error
        .expect("predicate-changed conflict must still raise Msg 3960");
    assert_eq!(err.number, 3960, "unexpected error: {err}");

    // Case 3: Committed update -> DELETE raises 3960.
    engine.execute(&mut snap, "BEGIN TRAN;");
    engine.execute(
        &mut writer,
        "UPDATE dbo.accounts SET balance = 170 WHERE id = 1;",
    );
    let err = engine
        .execute(&mut snap, "DELETE FROM dbo.accounts WHERE id = 1;")
        .error
        .expect("delete conflict under SNAPSHOT must raise Msg 3960");
    assert_eq!(err.number, 3960, "unexpected error: {err}");

    // Case 4: Disjoint row update succeeds.
    engine.execute(&mut snap, "BEGIN TRAN;");
    engine.execute(
        &mut writer,
        "UPDATE dbo.accounts SET balance = 180 WHERE id = 1;",
    );
    let ok = engine.execute(
        &mut snap,
        "UPDATE dbo.accounts SET balance = 222 WHERE id = 2; COMMIT TRAN;",
    );
    assert!(
        ok.error.is_none(),
        "disjoint row update must succeed: {:?}",
        ok.error
    );
}

#[test]
fn snapshot_isolation_waits_for_uncommitted_writer_then_conflicts_on_commit_or_succeeds_on_rollback()
 {
    let engine = setup();
    let mut admin = Session::new("demo", "sa");
    engine.execute(
        &mut admin,
        "ALTER DATABASE demo SET ALLOW_SNAPSHOT_ISOLATION ON",
    );

    // Part A: Writer holds X-lock, then COMMITS -> waiting SNAPSHOT writer gets 3960.
    {
        let mut writer = Session::new("demo", "writer");
        engine.execute(
            &mut writer,
            "BEGIN TRAN; UPDATE dbo.accounts SET balance = 111 WHERE id = 1;",
        );
        let engine_t = Arc::clone(&engine);
        let ready = Arc::new(Barrier::new(2));
        let ready_t = Arc::clone(&ready);
        let handle = thread::spawn(move || {
            let mut snap = Session::new("demo", "snap");
            engine_t.execute(
                &mut snap,
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRAN;",
            );
            ready_t.wait();
            engine_t.execute(
                &mut snap,
                "UPDATE dbo.accounts SET balance = 222 WHERE id = 1;",
            )
        });
        ready.wait();
        thread::sleep(std::time::Duration::from_millis(30));
        assert!(engine.execute(&mut writer, "COMMIT TRAN;").error.is_none());
        let outcome = handle.join().expect("thread panicked");
        let err = outcome
            .error
            .expect("waiting SNAPSHOT update must raise 3960 when holder commits");
        assert_eq!(err.number, 3960, "unexpected error: {err}");
    }

    // Part B: Writer holds X-lock, then ROLLS BACK -> waiting SNAPSHOT writer succeeds!
    {
        let mut writer = Session::new("demo", "writer");
        engine.execute(
            &mut writer,
            "BEGIN TRAN; UPDATE dbo.accounts SET balance = 333 WHERE id = 1;",
        );
        let engine_t = Arc::clone(&engine);
        let ready = Arc::new(Barrier::new(2));
        let ready_t = Arc::clone(&ready);
        let handle = thread::spawn(move || {
            let mut snap = Session::new("demo", "snap");
            engine_t.execute(
                &mut snap,
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRAN;",
            );
            ready_t.wait();
            engine_t.execute(
                &mut snap,
                "UPDATE dbo.accounts SET balance = 444 WHERE id = 1; COMMIT TRAN;",
            )
        });
        ready.wait();
        thread::sleep(std::time::Duration::from_millis(30));
        assert!(
            engine
                .execute(&mut writer, "ROLLBACK TRAN;")
                .error
                .is_none()
        );
        let outcome = handle.join().expect("thread panicked");
        assert!(
            outcome.error.is_none(),
            "waiting SNAPSHOT update must succeed when holder rolls back: {:?}",
            outcome.error
        );
    }
}

#[test]
fn rcsi_reads_see_a_committed_sequence() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let outcome = engine.execute(
        &mut session,
        "ALTER DATABASE demo SET READ_COMMITTED_SNAPSHOT ON;
         CREATE SEQUENCE dbo.s START WITH 10 INCREMENT BY 1;",
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);

    // RCSI resolves the sequence through the committed catalog; the runtime
    // counter is shared with the live object.
    let out = engine.execute(&mut session, "SELECT NEXT VALUE FOR dbo.s");
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(out.result_sets[0].rows, vec![vec![SqlValue::BigInt(10)]]);
}
