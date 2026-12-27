//! Catalog-backed metadata row sources.
//!
//! `sys.tables`, `sys.columns`, `sys.types` and `INFORMATION_SCHEMA.COLUMNS`
//! are generated from the catalog on demand instead of being stored as base
//! tables, so loading a schema cannot make them drift. The shapes are the
//! SQL Server ones clients read (`sysname`, `bit`, `int`, …), limited to the
//! columns this slice implements.

use noelle_types::{SqlType, SqlValue};

use super::table::{Table, TableColumn};
use super::{Database, normalize};

/// Resolves a metadata source by name, case-insensitively.
#[must_use]
pub fn source(database: &Database, name: &str) -> Option<Table> {
    match database.object_key(name)?.as_str() {
        "sys.tables" => Some(tables(database)),
        "sys.all_objects" => Some(all_objects(database)),
        "sys.all_columns" => Some(all_columns(database)),
        "sys.dm_exec_procedure_stats" => Some(procedure_stats(database)),
        "sys.dm_exec_requests" => Some(exec_requests(database)),
        "sys.dm_exec_sessions" => Some(exec_sessions(database)),
        "sys.views" => Some(views(database)),
        "sys.indexes" => Some(indexes(database)),
        "sys.index_columns" => Some(index_columns(database)),
        "sys.databases" => Some(databases(database)),
        "sys.database_files" => Some(database_files(database)),
        "sys.identity_columns" => Some(identity_columns(database)),
        "sys.default_constraints" => Some(default_constraints(database)),
        "sys.foreign_keys" => Some(foreign_keys(database)),
        "sys.foreign_key_columns" => Some(foreign_key_columns(database)),
        "sys.key_constraints" => Some(key_constraints(database)),
        "sys.triggers" => Some(triggers(database)),
        "sys.schemas" => Some(schemas()),
        "sys.extended_properties" => Some(extended_properties()),
        "sys.columns" => Some(columns(database)),
        "sys.parameters" => Some(parameters(database)),
        "sys.sequences" => Some(sequences(database)),
        "sys.types" => Some(types(database)),
        "information_schema.tables" => Some(information_schema_tables(database)),
        "information_schema.columns" => Some(information_schema_columns(database)),
        _ => None,
    }
}

fn sysname() -> SqlType {
    SqlType::NVarChar { length: 128 }
}

/// The synthetic database id `DB_ID()` and `sys.dm_exec_requests` agree on.
#[must_use]
pub fn database_id(name: &str) -> i32 {
    let normalized = normalize(super::resolve_name(name));
    match normalized.as_str() {
        "master" => 1,
        "tempdb" => 2,
        other => {
            // Distinct databases need distinct ids: parallel test workers each
            // connect to their own clone, and the DMVs are scoped by database.
            let mut hash = 2_166_136_261_u32;
            for byte in other.bytes() {
                hash ^= u32::from(byte);
                hash = hash.wrapping_mul(16_777_619);
            }
            3 + i32::try_from(hash % 1_000_000).unwrap_or(0)
        }
    }
}

fn procedure_stats(database: &Database) -> Table {
    let database_id = database_id(&database.name);
    let mut table = Table::new(
        "sys",
        "dm_exec_procedure_stats",
        vec![
            TableColumn::not_null("database_id", SqlType::Int),
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("execution_count", SqlType::BigInt),
            TableColumn::not_null("total_worker_time", SqlType::BigInt),
            TableColumn::not_null("total_logical_reads", SqlType::BigInt),
            TableColumn::not_null("total_rows", SqlType::BigInt),
            TableColumn::not_null("sql_handle", SqlType::VarBinary { length: 64 }),
        ],
    );
    for (object_id, execution_count) in database.procedure_executions() {
        table.push_row(vec![
            SqlValue::Int(database_id),
            SqlValue::Int(object_id),
            SqlValue::BigInt(execution_count),
            SqlValue::BigInt(0),
            SqlValue::BigInt(0),
            SqlValue::BigInt(0),
            SqlValue::Binary(Vec::new()),
        ]);
    }
    table
}

fn all_objects(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "all_objects",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("type", SqlType::Char { length: 2 }),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("schema_id", SqlType::Int),
        ],
    );
    let mut next = 1_i32;
    for table_source in database.tables() {
        table.push_row(vec![
            SqlValue::Int(next),
            SqlValue::String(table_source.name.clone()),
            SqlValue::String("U ".to_owned()),
            SqlValue::String("USER_TABLE".to_owned()),
            SqlValue::Int(1),
        ]);
        next = next.saturating_add(1);
    }
    for view in database.views() {
        table.push_row(vec![
            SqlValue::Int(next),
            SqlValue::String(view.name.clone()),
            SqlValue::String("V ".to_owned()),
            SqlValue::String("VIEW".to_owned()),
            SqlValue::Int(1),
        ]);
        next = next.saturating_add(1);
    }
    for routine in database.routines() {
        table.push_row(vec![
            SqlValue::Int(next),
            SqlValue::String(routine.name.clone()),
            SqlValue::String("P ".to_owned()),
            SqlValue::String("SQL_STORED_PROCEDURE".to_owned()),
            SqlValue::Int(1),
        ]);
        next = next.saturating_add(1);
    }
    for trigger in database.triggers() {
        table.push_row(vec![
            SqlValue::Int(next),
            SqlValue::String(trigger.name.clone()),
            SqlValue::String("TR".to_owned()),
            SqlValue::String("SQL_TRIGGER".to_owned()),
            SqlValue::Int(1),
        ]);
        next = next.saturating_add(1);
    }
    for sequence in database.sequences() {
        table.push_row(vec![
            SqlValue::Int(next),
            SqlValue::String(sequence.name.clone()),
            SqlValue::String("SO".to_owned()),
            SqlValue::String("SEQUENCE_OBJECT".to_owned()),
            SqlValue::Int(1),
        ]);
        next = next.saturating_add(1);
    }
    table
}

/// A synthetic `sys.all_columns`.
///
/// The view is T-SQL's usual tally-table source:
/// `SELECT TOP (10000) … FROM sys.all_columns a CROSS JOIN sys.all_columns b`.
/// A real instance has more than 10,000 rows, but noelle materialises cross
/// joins, so a faithful row count would build a 100-million-row intermediate.
/// One hundred rows make the self-cross product exactly the 10,000 rows the
/// tally pattern asks for.
fn all_columns(_database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "all_columns",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("column_id", SqlType::Int),
            TableColumn::not_null("system_type_id", SqlType::TinyInt),
            TableColumn::not_null("user_type_id", SqlType::Int),
            TableColumn::not_null("max_length", SqlType::SmallInt),
            TableColumn::not_null("precision", SqlType::TinyInt),
            TableColumn::not_null("scale", SqlType::TinyInt),
            TableColumn::not_null("is_nullable", SqlType::Bit),
            TableColumn::not_null("is_identity", SqlType::Bit),
            TableColumn::not_null("is_computed", SqlType::Bit),
            TableColumn::not_null("default_object_id", SqlType::Int),
            TableColumn::not_null(
                "generated_always_type_desc",
                SqlType::NVarChar { length: 60 },
            ),
            TableColumn::not_null("is_rowguidcol", SqlType::Bit),
        ],
    );
    for ordinal in 1..=100 {
        table.push_row(vec![
            SqlValue::Int(0),
            SqlValue::String(format!("syscol_{ordinal}")),
            SqlValue::Int(ordinal),
            SqlValue::TinyInt(56),
            SqlValue::Int(56),
            SqlValue::SmallInt(4),
            SqlValue::TinyInt(10),
            SqlValue::TinyInt(0),
            SqlValue::Bit(true),
            SqlValue::Bit(false),
            SqlValue::Bit(false),
            SqlValue::Int(0),
            SqlValue::String("NOT_APPLICABLE".to_owned()),
            SqlValue::Bit(false),
        ]);
    }
    table
}

fn databases(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "databases",
        vec![
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("database_id", SqlType::Int),
            TableColumn::not_null("state_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("is_read_committed_snapshot_on", SqlType::Bit),
            TableColumn::not_null("snapshot_isolation_state", SqlType::TinyInt),
        ],
    );
    let mut names = vec!["master".to_owned(), "tempdb".to_owned()];
    if !names
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&database.name))
    {
        names.push(database.name.clone());
    }
    for name in names {
        let is_current = name.eq_ignore_ascii_case(&database.name);
        table.push_row(vec![
            SqlValue::String(name.clone()),
            SqlValue::Int(database_id(&name)),
            SqlValue::String("ONLINE".to_owned()),
            SqlValue::Bit(is_current && database.read_committed_snapshot),
            SqlValue::TinyInt(u8::from(is_current && database.allow_snapshot_isolation)),
        ]);
    }
    table
}

fn database_files(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "database_files",
        vec![
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("physical_name", SqlType::NVarChar { length: 260 }),
            TableColumn::not_null("type", SqlType::Int),
        ],
    );
    table.push_row(vec![
        SqlValue::String(database.name.clone()),
        SqlValue::String(format!("/var/opt/mssql/data/{}.mdf", database.name)),
        SqlValue::Int(0),
    ]);
    table
}

fn exec_sessions(database: &Database) -> Table {
    let database_id = database_id(&database.name);
    let mut table = Table::new(
        "sys",
        "dm_exec_sessions",
        vec![
            TableColumn::not_null("session_id", SqlType::Int),
            TableColumn::not_null("database_id", SqlType::Int),
            TableColumn::not_null("program_name", SqlType::NVarChar { length: 128 }),
            TableColumn::not_null("is_user_process", SqlType::Bit),
            TableColumn::not_null("status", SqlType::NVarChar { length: 30 }),
            TableColumn::not_null("host_name", SqlType::NVarChar { length: 128 }),
            TableColumn::not_null("login_name", SqlType::NVarChar { length: 128 }),
            TableColumn::not_null("cpu_time", SqlType::Int),
            TableColumn::not_null("logical_reads", SqlType::BigInt),
            TableColumn::not_null("reads", SqlType::BigInt),
            TableColumn::not_null("writes", SqlType::BigInt),
        ],
    );
    let running: std::collections::BTreeSet<i32> = crate::activity::requests()
        .into_iter()
        .map(|request| request.session_id)
        .collect();
    table.rows = crate::activity::live_sessions()
        .into_iter()
        .filter(|session| session.database_id == database_id)
        .map(|session| {
            vec![
                SqlValue::Int(session.session_id),
                SqlValue::Int(session.database_id),
                SqlValue::String(session.program_name),
                SqlValue::Bit(true),
                SqlValue::String(if running.contains(&session.session_id) {
                    "running".to_owned()
                } else {
                    "sleeping".to_owned()
                }),
                SqlValue::String("noelle".to_owned()),
                SqlValue::String("sa".to_owned()),
                SqlValue::Int(0),
                SqlValue::BigInt(crate::activity::logical_reads(session.key)),
                SqlValue::BigInt(crate::activity::logical_reads(session.key)),
                SqlValue::BigInt(0),
            ]
        })
        .collect();
    table
}

fn exec_requests(database: &Database) -> Table {
    let database_id = database_id(&database.name);
    let mut table = Table::new(
        "sys",
        "dm_exec_requests",
        vec![
            TableColumn::not_null("session_id", SqlType::Int),
            TableColumn::not_null("command", SqlType::NVarChar { length: 32 }),
            TableColumn::not_null("database_id", SqlType::Int),
            TableColumn::nullable("blocking_session_id", SqlType::Int),
            TableColumn::nullable("wait_type", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("sql_handle", SqlType::VarBinary { length: 64 }),
        ],
    );
    table.rows = crate::activity::requests()
        .into_iter()
        .filter(|request| request.database_id == database_id)
        .map(|request| {
            vec![
                SqlValue::Int(request.session_id),
                SqlValue::String(request.command),
                SqlValue::Int(request.database_id),
                request
                    .blocking_session_id
                    .map_or(SqlValue::Null, SqlValue::Int),
                request.wait_type.map_or(SqlValue::Null, SqlValue::String),
                SqlValue::Binary(crate::activity::sql_handle(request.key)),
            ]
        })
        .collect();
    table
}

/// The synthetic object id `sys.tables`, `sys.columns` and `sys.views` agree
/// on: tables first, then views, then routines, in catalog order.
#[must_use]
pub fn object_id(database: &Database, name: &str) -> Option<i32> {
    let wanted = normalize(super::resolve_name(name));
    let mut next = 1_i32;
    for table in database.tables() {
        if normalize(&table.name) == wanted {
            return Some(next);
        }
        next = next.saturating_add(1);
    }
    for view in database.views() {
        if normalize(&view.name) == wanted {
            return Some(next);
        }
        next = next.saturating_add(1);
    }
    for routine in database.routines() {
        if normalize(&routine.name) == wanted {
            return Some(next);
        }
        next = next.saturating_add(1);
    }
    for trigger in database.triggers() {
        if normalize(&trigger.name) == wanted {
            return Some(next);
        }
        next = next.saturating_add(1);
    }
    for sequence in database.sequences() {
        if normalize(&sequence.name) == wanted {
            return Some(next);
        }
        next = next.saturating_add(1);
    }
    None
}

/// The inverse of [`object_id`]: the object's bare name for a synthetic id.
#[must_use]
pub fn object_name(database: &Database, object_id: i32) -> Option<String> {
    let wanted = usize::try_from(object_id).ok()?;
    let mut next = 1_usize;
    for table in database.tables() {
        if next == wanted {
            return Some(table.name.clone());
        }
        next += 1;
    }
    for view in database.views() {
        if next == wanted {
            return Some(view.name.clone());
        }
        next += 1;
    }
    for routine in database.routines() {
        if next == wanted {
            return Some(routine.name.clone());
        }
        next += 1;
    }
    for trigger in database.triggers() {
        if next == wanted {
            return Some(trigger.name.clone());
        }
        next += 1;
    }
    for sequence in database.sequences() {
        if next == wanted {
            return Some(sequence.name.clone());
        }
        next += 1;
    }
    None
}

fn sequences(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "sequences",
        vec![
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("schema_id", SqlType::Int),
            TableColumn::not_null("type", SqlType::Char { length: 2 }),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("start_value", SqlType::BigInt),
            TableColumn::not_null("increment", SqlType::BigInt),
            TableColumn::not_null("minimum_value", SqlType::BigInt),
            TableColumn::not_null("maximum_value", SqlType::BigInt),
            TableColumn::not_null("is_cycling", SqlType::Bit),
            TableColumn::not_null("is_cached", SqlType::Bit),
            TableColumn::not_null("current_value", SqlType::BigInt),
            TableColumn::not_null("is_exhausted", SqlType::Bit),
            TableColumn::not_null("system_type_id", SqlType::TinyInt),
            TableColumn::not_null("user_type_id", SqlType::Int),
        ],
    );
    let base = database.tables.len()
        + database.views.len()
        + database.routines.len()
        + database.triggers.len();
    for (index, sequence) in database.sequences().enumerate() {
        let object_id = i32::try_from(base + index + 1).unwrap_or(i32::MAX);
        let shape = TypeShape::of(sequence.data_type);
        table.push_row(vec![
            SqlValue::String(sequence.name.clone()),
            SqlValue::Int(object_id),
            SqlValue::Int(1),
            SqlValue::String("SO".to_owned()),
            SqlValue::String("SEQUENCE_OBJECT".to_owned()),
            SqlValue::BigInt(i64::try_from(sequence.start_value).unwrap_or(0)),
            SqlValue::BigInt(i64::try_from(sequence.increment).unwrap_or(1)),
            SqlValue::BigInt(i64::try_from(sequence.min_value).unwrap_or(i64::MIN)),
            SqlValue::BigInt(i64::try_from(sequence.max_value).unwrap_or(i64::MAX)),
            SqlValue::Bit(sequence.is_cycling),
            SqlValue::Bit(sequence.is_cached),
            SqlValue::BigInt(i64::try_from(sequence.current_value()).unwrap_or(0)),
            SqlValue::Bit(sequence.is_exhausted()),
            SqlValue::TinyInt(shape.system_type_id),
            SqlValue::Int(i32::from(shape.system_type_id)),
        ]);
    }
    table
}

fn default_constraints(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "default_constraints",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("parent_object_id", SqlType::Int),
            TableColumn::not_null("parent_column_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::nullable("definition", SqlType::NVarChar { length: 4000 }),
        ],
    );
    let mut next = 100_000_i32;
    for (position, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        for (index, column) in table_source.columns.iter().enumerate() {
            let Some(name) = &column.default_constraint else {
                continue;
            };
            next = next.saturating_add(1);
            table.push_row(vec![
                SqlValue::Int(next),
                SqlValue::Int(object_id),
                SqlValue::Int(i32::try_from(index + 1).unwrap_or(i32::MAX)),
                SqlValue::String(name.clone()),
                column.default.as_ref().map_or(SqlValue::Null, |default| {
                    SqlValue::String(format!("({})", default.display_name()))
                }),
            ]);
        }
    }
    table
}

fn foreign_keys(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "foreign_keys",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("parent_object_id", SqlType::Int),
            TableColumn::not_null("referenced_object_id", SqlType::Int),
            TableColumn::not_null("is_disabled", SqlType::Bit),
            TableColumn::not_null("is_not_trusted", SqlType::Bit),
        ],
    );
    let mut next = 200_000_i32;
    for (position, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        for (index, foreign_key) in table_source.foreign_keys.iter().enumerate() {
            next = next.saturating_add(1);
            let referenced = object_id_of(database, &foreign_key.referenced_table);
            table.push_row(vec![
                SqlValue::Int(next),
                SqlValue::String(
                    foreign_key
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("FK_{}_{}", table_source.name, index + 1)),
                ),
                SqlValue::Int(object_id),
                referenced.map_or(SqlValue::Null, SqlValue::Int),
                SqlValue::Bit(false),
                SqlValue::Bit(false),
            ]);
        }
    }
    table
}

fn triggers(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "triggers",
        vec![
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("parent_class", SqlType::TinyInt),
            TableColumn::not_null("parent_class_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("parent_id", SqlType::Int),
            TableColumn::not_null("type", SqlType::Char { length: 2 }),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("is_disabled", SqlType::Bit),
            TableColumn::not_null("is_instead_of_trigger", SqlType::Bit),
        ],
    );
    let mut next = 400_000_i32;
    for trigger in database.triggers.values() {
        next = next.saturating_add(1);
        let parent_id = object_id_of(database, &trigger.table).unwrap_or(0);
        table.push_row(vec![
            SqlValue::String(trigger.name.clone()),
            SqlValue::Int(next),
            SqlValue::TinyInt(1),
            SqlValue::String("OBJECT_OR_COLUMN".to_owned()),
            SqlValue::Int(parent_id),
            SqlValue::String("TR".to_owned()),
            SqlValue::String("SQL_TRIGGER".to_owned()),
            SqlValue::Bit(trigger.disabled),
            SqlValue::Bit(trigger.timing == crate::ir::TriggerTiming::InsteadOf),
        ]);
    }
    table
}

fn key_constraints(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "key_constraints",
        vec![
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("parent_object_id", SqlType::Int),
            TableColumn::not_null("type", SqlType::Char { length: 2 }),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("unique_index_id", SqlType::Int),
        ],
    );
    let mut next = 500_000_i32;
    for (position, table_source) in database.tables().enumerate() {
        let parent_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        if let Some(pk) = &table_source.primary_key {
            next = next.saturating_add(1);
            table.push_row(vec![
                SqlValue::String(
                    pk.name
                        .clone()
                        .unwrap_or_else(|| format!("PK_{}", table_source.name)),
                ),
                SqlValue::Int(next),
                SqlValue::Int(parent_id),
                SqlValue::String("PK".to_owned()),
                SqlValue::String("PRIMARY_KEY_CONSTRAINT".to_owned()),
                SqlValue::Int(1),
            ]);
        }
        for (idx, uq) in table_source.uniques.iter().enumerate() {
            next = next.saturating_add(1);
            table.push_row(vec![
                SqlValue::String(
                    uq.name
                        .clone()
                        .unwrap_or_else(|| format!("UQ_{}_{}", table_source.name, idx + 1)),
                ),
                SqlValue::Int(next),
                SqlValue::Int(parent_id),
                SqlValue::String("UQ".to_owned()),
                SqlValue::String("UNIQUE_CONSTRAINT".to_owned()),
                SqlValue::Int(i32::try_from(idx + 2).unwrap_or(i32::MAX)),
            ]);
        }
    }
    table
}

fn foreign_key_columns(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "foreign_key_columns",
        vec![
            TableColumn::not_null("constraint_object_id", SqlType::Int),
            TableColumn::not_null("constraint_column_id", SqlType::Int),
            TableColumn::not_null("parent_object_id", SqlType::Int),
            TableColumn::not_null("parent_column_id", SqlType::Int),
            TableColumn::not_null("referenced_object_id", SqlType::Int),
            TableColumn::not_null("referenced_column_id", SqlType::Int),
        ],
    );
    let mut next = 200_000_i32;
    for (position, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        for foreign_key in &table_source.foreign_keys {
            next = next.saturating_add(1);
            let referenced = object_id_of(database, &foreign_key.referenced_table);
            for (index, column) in foreign_key.columns.iter().enumerate() {
                let parent_column = table_source
                    .column_index(column)
                    .and_then(|position| i32::try_from(position + 1).ok());
                let referenced_column = database
                    .table(&foreign_key.referenced_table)
                    .and_then(|target| target.column_index(&foreign_key.referenced_columns[index]))
                    .and_then(|position| i32::try_from(position + 1).ok());
                table.push_row(vec![
                    SqlValue::Int(next),
                    SqlValue::Int(i32::try_from(index + 1).unwrap_or(i32::MAX)),
                    SqlValue::Int(object_id),
                    parent_column.map_or(SqlValue::Null, SqlValue::Int),
                    referenced.map_or(SqlValue::Null, SqlValue::Int),
                    referenced_column.map_or(SqlValue::Null, SqlValue::Int),
                ]);
            }
        }
    }
    table
}

fn object_id_of(database: &Database, name: &str) -> Option<i32> {
    object_id(database, name)
}

fn identity_columns(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "identity_columns",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("column_id", SqlType::Int),
            TableColumn::not_null(
                "seed_value",
                SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
            ),
            TableColumn::not_null(
                "increment_value",
                SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
            ),
            TableColumn::nullable(
                "last_value",
                SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
            ),
        ],
    );
    for (position, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        let Some(index) = table_source.identity_column() else {
            continue;
        };
        let column = &table_source.columns[index];
        let identity = column.identity.expect("an identity column has its seed");
        table.push_row(vec![
            SqlValue::Int(object_id),
            SqlValue::String(column.name.clone()),
            SqlValue::Int(i32::try_from(index + 1).unwrap_or(i32::MAX)),
            SqlValue::Decimal(rust_decimal::Decimal::from(identity.seed)),
            SqlValue::Decimal(rust_decimal::Decimal::from(identity.increment)),
            table_source
                .current_identity(index)
                .map_or(SqlValue::Null, |value| {
                    SqlValue::Decimal(rust_decimal::Decimal::from(value))
                }),
        ]);
    }
    table
}

/// `COL_LENGTH(table, column)`: the declared byte length, `-1` for `(max)`,
/// or `None` when the table or column is unknown.
#[must_use]
pub fn column_length(database: &Database, table: &str, column: &str) -> Option<i32> {
    let table = database.table(table)?;
    let index = table.column_index(column)?;
    let shape = TypeShape::of(table.columns[index].data_type);
    Some(i32::from(shape.max_length))
}

/// `COLUMNPROPERTY(object_id, column, property)`. Unknown objects, columns
/// and properties report `NULL`, as SQL Server does.
#[must_use]
pub fn column_property(
    database: &Database,
    object_id: i32,
    column: &str,
    property: &str,
) -> Option<SqlValue> {
    let position = usize::try_from(object_id).ok()?;
    let table = database.tables().nth(position.checked_sub(1)?)?;
    let index = table.column_index(column)?;
    let column = table.column(index)?;
    let shape = TypeShape::of(column.data_type);
    Some(match property.to_ascii_lowercase().as_str() {
        "isidentity" => SqlValue::Int(i32::from(column.identity.is_some())),
        "allowsnull" => SqlValue::Int(i32::from(column.nullable)),
        "columnid" => SqlValue::Int(i32::try_from(index + 1).unwrap_or(i32::MAX)),
        "iscomputed" => SqlValue::Int(0),
        "precision" => SqlValue::Int(i32::from(shape.precision)),
        "scale" => SqlValue::Int(i32::from(shape.scale)),
        _ => return None,
    })
}

fn tables(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "tables",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("schema_id", SqlType::Int),
            TableColumn::not_null("type", SqlType::Char { length: 2 }),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("is_tracked_by_cdc", SqlType::Bit),
        ],
    );
    for (index, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(index + 1).unwrap_or(i32::MAX);
        table.push_row(vec![
            SqlValue::Int(object_id),
            SqlValue::String(table_source.name.clone()),
            SqlValue::Int(1),
            SqlValue::String("U ".to_owned()),
            SqlValue::String("USER_TABLE".to_owned()),
            SqlValue::Bit(table_source.is_tracked_by_cdc),
        ]);
    }
    table
}

fn columns(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "columns",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("column_id", SqlType::Int),
            TableColumn::not_null("system_type_id", SqlType::TinyInt),
            TableColumn::not_null("user_type_id", SqlType::Int),
            TableColumn::not_null("max_length", SqlType::SmallInt),
            TableColumn::not_null("precision", SqlType::TinyInt),
            TableColumn::not_null("scale", SqlType::TinyInt),
            TableColumn::not_null("is_nullable", SqlType::Bit),
            TableColumn::not_null("is_identity", SqlType::Bit),
            TableColumn::not_null("is_computed", SqlType::Bit),
            TableColumn::not_null("default_object_id", SqlType::Int),
            TableColumn::not_null(
                "generated_always_type_desc",
                SqlType::NVarChar { length: 60 },
            ),
            TableColumn::not_null("is_rowguidcol", SqlType::Bit),
        ],
    );
    for (index, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(index + 1).unwrap_or(i32::MAX);
        for (position, column) in table_source.columns.iter().enumerate() {
            let shape = TypeShape::of(column.data_type);
            let type_id =
                if column.is_numeric && matches!(column.data_type, SqlType::Decimal { .. }) {
                    108
                } else {
                    shape.system_type_id
                };
            table.push_row(vec![
                SqlValue::Int(object_id),
                SqlValue::String(column.name.clone()),
                SqlValue::Int(i32::try_from(position + 1).unwrap_or(i32::MAX)),
                SqlValue::TinyInt(type_id),
                SqlValue::Int(type_id.into()),
                SqlValue::SmallInt(shape.max_length),
                SqlValue::TinyInt(shape.precision),
                SqlValue::TinyInt(shape.scale),
                SqlValue::Bit(column.nullable),
                SqlValue::Bit(column.identity.is_some()),
                SqlValue::Bit(false),
                SqlValue::Int(0),
                SqlValue::String("NOT_APPLICABLE".to_owned()),
                SqlValue::Bit(false),
            ]);
        }
    }
    table
}

/// One row per routine parameter. A scalar function also reports its return
/// value as parameter 0 with an empty name, as SQL Server does.
fn parameters(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "parameters",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("parameter_id", SqlType::Int),
            TableColumn::not_null("system_type_id", SqlType::TinyInt),
            TableColumn::not_null("user_type_id", SqlType::Int),
            TableColumn::not_null("max_length", SqlType::SmallInt),
            TableColumn::not_null("precision", SqlType::TinyInt),
            TableColumn::not_null("scale", SqlType::TinyInt),
            TableColumn::not_null("is_output", SqlType::Bit),
            TableColumn::not_null("has_default_value", SqlType::Bit),
            TableColumn::not_null("is_readonly", SqlType::Bit),
            TableColumn::not_null("is_nullable", SqlType::Bit),
        ],
    );
    let first = database.tables().count() + database.views().count();
    for (index, routine) in database.routines().enumerate() {
        let object_id = i32::try_from(first + index + 1).unwrap_or(i32::MAX);
        let mut push = |name: String,
                        id: usize,
                        data_type: SqlType,
                        output: bool,
                        default: bool,
                        readonly: bool| {
            let shape = TypeShape::of(data_type);
            table.push_row(vec![
                SqlValue::Int(object_id),
                SqlValue::String(name),
                SqlValue::Int(i32::try_from(id).unwrap_or(i32::MAX)),
                SqlValue::TinyInt(shape.system_type_id),
                SqlValue::Int(shape.system_type_id.into()),
                SqlValue::SmallInt(shape.max_length),
                SqlValue::TinyInt(shape.precision),
                SqlValue::TinyInt(shape.scale),
                SqlValue::Bit(output),
                SqlValue::Bit(default),
                SqlValue::Bit(readonly),
                SqlValue::Bit(true),
            ]);
        };
        if let Some(returns) = routine.returns {
            push(String::new(), 0, returns, true, false, false);
        }
        for (position, parameter) in routine.parameters.iter().enumerate() {
            push(
                format!("@{}", parameter.name),
                position + 1,
                parameter.data_type,
                parameter.output,
                parameter.default.is_some(),
                parameter.table,
            );
        }
    }
    table
}

fn types(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "types",
        vec![
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("system_type_id", SqlType::TinyInt),
            TableColumn::not_null("user_type_id", SqlType::Int),
            TableColumn::not_null("max_length", SqlType::SmallInt),
            TableColumn::not_null("precision", SqlType::TinyInt),
            TableColumn::not_null("scale", SqlType::TinyInt),
            TableColumn::not_null("is_nullable", SqlType::Bit),
            TableColumn::not_null("is_user_defined", SqlType::Bit),
            TableColumn::not_null("schema_id", SqlType::Int),
        ],
    );
    let mut names = std::collections::BTreeSet::new();
    for table_source in database.tables() {
        for column in &table_source.columns {
            let type_name =
                if column.is_numeric && matches!(column.data_type, SqlType::Decimal { .. }) {
                    "numeric"
                } else {
                    column.data_type.base_name()
                };
            names.insert(type_name);
        }
    }
    for name in names {
        let data_type = sample_type(name);
        let shape = TypeShape::of(data_type);
        let type_id = if name == "numeric" {
            108
        } else {
            shape.system_type_id
        };
        table.push_row(vec![
            SqlValue::String(name.to_owned()),
            SqlValue::TinyInt(type_id),
            SqlValue::Int(i32::from(type_id)),
            SqlValue::SmallInt(shape.max_length),
            SqlValue::TinyInt(shape.precision),
            SqlValue::TinyInt(shape.scale),
            SqlValue::Bit(true),
            SqlValue::Bit(false),
            SqlValue::Int(1),
        ]);
    }
    table
}

fn schemas() -> Table {
    let mut table = Table::new(
        "sys",
        "schemas",
        vec![
            TableColumn::not_null("schema_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
        ],
    );
    table.push_row(vec![SqlValue::Int(1), SqlValue::String("dbo".to_owned())]);
    table
}

fn views(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "views",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("schema_id", SqlType::Int),
            TableColumn::not_null("type", SqlType::Char { length: 2 }),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
        ],
    );
    let base = database.tables().count();
    for (index, view) in database.views().enumerate() {
        let object_id = i32::try_from(base + index + 1).unwrap_or(i32::MAX);
        table.push_row(vec![
            SqlValue::Int(object_id),
            SqlValue::String(view.name.clone()),
            SqlValue::Int(1),
            SqlValue::String("V ".to_owned()),
            SqlValue::String("VIEW".to_owned()),
        ]);
    }
    table
}

fn indexes(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "indexes",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::not_null("index_id", SqlType::Int),
            TableColumn::not_null("type", SqlType::TinyInt),
            TableColumn::not_null("type_desc", SqlType::NVarChar { length: 60 }),
            TableColumn::not_null("is_unique", SqlType::Bit),
            TableColumn::not_null("is_primary_key", SqlType::Bit),
            TableColumn::not_null("is_unique_constraint", SqlType::Bit),
            TableColumn::not_null("has_filter", SqlType::Bit),
            TableColumn::nullable("filter_definition", SqlType::NVarChar { length: 4000 }),
        ],
    );
    for (position, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        let mut index_id = 1_i32;
        for constraint in table_source
            .primary_key
            .iter()
            .chain(table_source.uniques.iter())
        {
            let primary = table_source.primary_key.as_ref() == Some(constraint);
            table.push_row(vec![
                SqlValue::Int(object_id),
                SqlValue::String(constraint_name(
                    constraint.name.as_deref(),
                    table_source,
                    primary,
                )),
                SqlValue::Int(index_id),
                SqlValue::TinyInt(if constraint.clustered { 1 } else { 2 }),
                SqlValue::String(
                    if constraint.clustered {
                        "CLUSTERED"
                    } else {
                        "NONCLUSTERED"
                    }
                    .to_owned(),
                ),
                SqlValue::Bit(true),
                SqlValue::Bit(primary),
                SqlValue::Bit(!primary),
                SqlValue::Bit(false),
                SqlValue::Null,
            ]);
            index_id = index_id.saturating_add(1);
        }
        for index in &table_source.indexes {
            table.push_row(vec![
                SqlValue::Int(object_id),
                SqlValue::String(index.name.clone()),
                SqlValue::Int(index_id),
                SqlValue::TinyInt(2),
                SqlValue::String("NONCLUSTERED".to_owned()),
                SqlValue::Bit(index.unique),
                SqlValue::Bit(false),
                SqlValue::Bit(false),
                SqlValue::Bit(index.filter.is_some()),
                index.filter.as_ref().map_or(SqlValue::Null, |filter| {
                    SqlValue::String(filter.display_name())
                }),
            ]);
            index_id = index_id.saturating_add(1);
        }
    }
    table
}

/// One row per column of every primary-key, unique, and secondary index.
///
/// Kysely's migrator probes this view before it creates an index:
/// `IF NOT EXISTS (SELECT 1 FROM sys.index_columns … WHERE key_ordinal = 1 …)`.
fn index_columns(database: &Database) -> Table {
    let mut table = Table::new(
        "sys",
        "index_columns",
        vec![
            TableColumn::not_null("object_id", SqlType::Int),
            TableColumn::not_null("index_id", SqlType::Int),
            TableColumn::not_null("index_column_id", SqlType::Int),
            TableColumn::not_null("column_id", SqlType::Int),
            TableColumn::not_null("key_ordinal", SqlType::TinyInt),
            TableColumn::not_null("partition_ordinal", SqlType::TinyInt),
            TableColumn::not_null("is_descending_key", SqlType::Bit),
            TableColumn::not_null("is_included_column", SqlType::Bit),
        ],
    );
    for (position, table_source) in database.tables().enumerate() {
        let object_id = i32::try_from(position + 1).unwrap_or(i32::MAX);
        let mut index_id = 1_i32;
        let mut add_index = |index_id: i32, key: &[String], include: &[String]| {
            let mut index_column_id = 0_i32;
            for (ordinal, column) in key.iter().enumerate() {
                let Some(column_id) = table_source.column_index(column) else {
                    continue;
                };
                index_column_id = index_column_id.saturating_add(1);
                table.push_row(vec![
                    SqlValue::Int(object_id),
                    SqlValue::Int(index_id),
                    SqlValue::Int(index_column_id),
                    SqlValue::Int(i32::try_from(column_id + 1).unwrap_or(i32::MAX)),
                    SqlValue::TinyInt(u8::try_from(ordinal + 1).unwrap_or(u8::MAX)),
                    SqlValue::TinyInt(0),
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                ]);
            }
            for column in include {
                let Some(column_id) = table_source.column_index(column) else {
                    continue;
                };
                index_column_id = index_column_id.saturating_add(1);
                table.push_row(vec![
                    SqlValue::Int(object_id),
                    SqlValue::Int(index_id),
                    SqlValue::Int(index_column_id),
                    SqlValue::Int(i32::try_from(column_id + 1).unwrap_or(i32::MAX)),
                    SqlValue::TinyInt(0),
                    SqlValue::TinyInt(0),
                    SqlValue::Bit(false),
                    SqlValue::Bit(true),
                ]);
            }
        };
        for constraint in table_source
            .primary_key
            .iter()
            .chain(table_source.uniques.iter())
        {
            add_index(index_id, &constraint.columns, &[]);
            index_id = index_id.saturating_add(1);
        }
        for index in &table_source.indexes {
            add_index(index_id, &index.columns, &index.include);
            index_id = index_id.saturating_add(1);
        }
    }
    table
}

/// SQL Server names an unnamed key constraint after its table.
fn constraint_name(name: Option<&str>, table: &Table, primary: bool) -> String {
    match (name, primary) {
        (Some(name), _) => name.to_owned(),
        (None, true) => format!("PK_{}", table.name),
        (None, false) => format!("UQ_{}", table.name),
    }
}

fn extended_properties() -> Table {
    Table::new(
        "sys",
        "extended_properties",
        vec![
            TableColumn::not_null("major_id", SqlType::Int),
            TableColumn::not_null("minor_id", SqlType::Int),
            TableColumn::not_null("name", sysname()),
            TableColumn::nullable("value", SqlType::NVarChar { length: 4000 }),
        ],
    )
}

/// A representative type for `sys.types`, where the declared width does not
/// matter: `varchar(max)` still reports as `varchar`.
fn sample_type(name: &str) -> SqlType {
    match name {
        "tinyint" => SqlType::TinyInt,
        "smallint" => SqlType::SmallInt,
        "int" => SqlType::Int,
        "bigint" => SqlType::BigInt,
        "bit" => SqlType::Bit,
        "decimal" | "numeric" => SqlType::DEFAULT_DECIMAL,
        "money" => SqlType::Money,
        "smallmoney" => SqlType::SmallMoney,
        "real" => SqlType::Real,
        "float" => SqlType::Float,
        "char" => SqlType::Char { length: 1 },
        "varchar" => SqlType::VarChar { length: 1 },
        "nchar" => SqlType::NChar { length: 1 },
        "nvarchar" => SqlType::NVarChar { length: 1 },
        "binary" => SqlType::Binary { length: 1 },
        "varbinary" => SqlType::VarBinary { length: 1 },
        "date" => SqlType::Date,
        "time" => SqlType::Time { scale: 7 },
        "datetime" => SqlType::DateTime,
        "datetime2" => SqlType::DateTime2 { scale: 7 },
        "smalldatetime" => SqlType::SmallDateTime,
        "uniqueidentifier" => SqlType::UniqueIdentifier,
        "xml" => SqlType::Xml,
        "geography" => SqlType::Geography,
        _ => SqlType::Xml,
    }
}

fn information_schema_tables(database: &Database) -> Table {
    let mut table = Table::new(
        "INFORMATION_SCHEMA",
        "TABLES",
        vec![
            TableColumn::not_null("TABLE_CATALOG", sysname()),
            TableColumn::not_null("TABLE_SCHEMA", sysname()),
            TableColumn::not_null("TABLE_NAME", sysname()),
            TableColumn::not_null("TABLE_TYPE", SqlType::VarChar { length: 10 }),
        ],
    );
    for table_source in database.tables() {
        table.push_row(vec![
            SqlValue::String(database.name.clone()),
            SqlValue::String(table_source.schema.clone()),
            SqlValue::String(table_source.name.clone()),
            SqlValue::String("BASE TABLE".to_owned()),
        ]);
    }
    for view in database.views() {
        table.push_row(vec![
            SqlValue::String(database.name.clone()),
            SqlValue::String(view.schema.clone()),
            SqlValue::String(view.name.clone()),
            SqlValue::String("VIEW".to_owned()),
        ]);
    }
    table
}

fn information_schema_columns(database: &Database) -> Table {
    let mut table = Table::new(
        "INFORMATION_SCHEMA",
        "COLUMNS",
        vec![
            TableColumn::not_null("TABLE_CATALOG", sysname()),
            TableColumn::not_null("TABLE_SCHEMA", sysname()),
            TableColumn::not_null("TABLE_NAME", sysname()),
            TableColumn::not_null("COLUMN_NAME", sysname()),
            TableColumn::not_null("ORDINAL_POSITION", SqlType::Int),
            TableColumn::nullable("COLUMN_DEFAULT", SqlType::NVarChar { length: 4000 }),
            TableColumn::not_null("IS_NULLABLE", SqlType::VarChar { length: 3 }),
            TableColumn::not_null("DATA_TYPE", sysname()),
            TableColumn::nullable("CHARACTER_MAXIMUM_LENGTH", SqlType::Int),
            TableColumn::nullable("CHARACTER_OCTET_LENGTH", SqlType::Int),
            TableColumn::nullable("NUMERIC_PRECISION", SqlType::TinyInt),
            TableColumn::nullable("NUMERIC_SCALE", SqlType::Int),
            TableColumn::nullable("DATETIME_PRECISION", SqlType::Int),
        ],
    );
    for table_source in database.tables() {
        for (position, column) in table_source.columns.iter().enumerate() {
            let shape = TypeShape::of(column.data_type);
            table.push_row(vec![
                SqlValue::String(database.name.clone()),
                SqlValue::String(table_source.schema.clone()),
                SqlValue::String(table_source.name.clone()),
                SqlValue::String(column.name.clone()),
                SqlValue::Int(i32::try_from(position + 1).unwrap_or(i32::MAX)),
                column.default.as_ref().map_or(SqlValue::Null, |default| {
                    SqlValue::String(format_default_definition(default))
                }),
                SqlValue::String(if column.nullable { "YES" } else { "NO" }.to_owned()),
                SqlValue::String(
                    if (column.declared_numeric || column.is_numeric)
                        && matches!(column.data_type, SqlType::Decimal { .. })
                    {
                        "numeric"
                    } else {
                        column.data_type.base_name()
                    }
                    .to_owned(),
                ),
                shape.character_maximum_length,
                shape.character_octet_length,
                shape
                    .numeric_precision
                    .map_or(SqlValue::Null, SqlValue::TinyInt),
                shape.numeric_scale,
                shape.datetime_precision,
            ]);
        }
    }
    table
}

/// Formats a column `DEFAULT` expression the way SQL Server stores it in
/// `INFORMATION_SCHEMA.COLUMNS.COLUMN_DEFAULT` and `sys.default_constraints`.
fn format_default_definition(expr: &crate::ir::Expr) -> String {
    match expr {
        crate::ir::Expr::Literal(SqlValue::String(s)) => {
            format!("('{}')", s.replace('\'', "''"))
        }
        crate::ir::Expr::Literal(
            v @ (SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Decimal(_)
            | SqlValue::Money(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Bit(_)),
        ) => format!("(({}))", v.to_display_string()),
        _ => format!("({})", expr.display_name()),
    }
}

/// The `sys.columns`/`INFORMATION_SCHEMA.COLUMNS` shape of one declared type.
struct TypeShape {
    system_type_id: u8,
    max_length: i16,
    precision: u8,
    scale: u8,
    character_maximum_length: SqlValue,
    character_octet_length: SqlValue,
    numeric_precision: Option<u8>,
    numeric_scale: SqlValue,
    datetime_precision: SqlValue,
}

impl TypeShape {
    fn of(data_type: SqlType) -> Self {
        let system_type_id = system_type_id(data_type);
        let max_length = match data_type {
            SqlType::Char { length }
            | SqlType::VarChar { length }
            | SqlType::Binary { length }
            | SqlType::VarBinary { length } => {
                if length == noelle_types::MAX_LENGTH {
                    -1
                } else {
                    i16::try_from(length).unwrap_or(i16::MAX)
                }
            }
            SqlType::NChar { length } | SqlType::NVarChar { length } => {
                if length == noelle_types::MAX_LENGTH {
                    -1
                } else {
                    i16::try_from(u32::from(length) * 2).unwrap_or(i16::MAX)
                }
            }
            SqlType::Xml => -1,
            // A CLR UDT is variable length in SQL Server's catalog; the wire
            // form is the documented `nvarchar(max)` text fallback.
            SqlType::Geography => -1,
            other => i16::try_from(other.max_byte_length()).unwrap_or(i16::MAX),
        };
        let character_length = match data_type {
            SqlType::Char { length }
            | SqlType::VarChar { length }
            | SqlType::NChar { length }
            | SqlType::NVarChar { length }
            | SqlType::Binary { length }
            | SqlType::VarBinary { length } => Some(length),
            _ => None,
        };
        let (character_maximum_length, character_octet_length) = match character_length {
            Some(length) if length == noelle_types::MAX_LENGTH => {
                (SqlValue::Int(-1), SqlValue::Int(-1))
            }
            Some(length) => {
                let length = i32::from(length);
                let octets = match data_type {
                    SqlType::NChar { .. } | SqlType::NVarChar { .. } => length.saturating_mul(2),
                    _ => length,
                };
                (SqlValue::Int(length), SqlValue::Int(octets))
            }
            None => (SqlValue::Null, SqlValue::Null),
        };
        let (precision, scale) = numeric_shape(data_type);
        Self {
            system_type_id,
            max_length,
            precision: precision.unwrap_or(0),
            scale,
            character_maximum_length,
            character_octet_length,
            numeric_precision: precision,
            numeric_scale: numeric_scale(data_type),
            datetime_precision: datetime_precision(data_type),
        }
    }
}

fn system_type_id(data_type: SqlType) -> u8 {
    match data_type {
        SqlType::TinyInt => 48,
        SqlType::SmallInt => 52,
        SqlType::Int => 56,
        SqlType::BigInt => 127,
        SqlType::Bit => 104,
        SqlType::Decimal { .. } => 106,
        SqlType::Money => 60,
        SqlType::SmallMoney => 122,
        SqlType::Real => 59,
        SqlType::Float => 62,
        SqlType::Char { .. } => 175,
        SqlType::VarChar { .. } => 167,
        SqlType::NChar { .. } => 239,
        SqlType::NVarChar { .. } => 231,
        SqlType::Binary { .. } => 173,
        SqlType::VarBinary { .. } => 165,
        SqlType::Date => 40,
        SqlType::Time { .. } => 41,
        SqlType::DateTime => 61,
        SqlType::DateTime2 { .. } => 42,
        SqlType::SmallDateTime => 58,
        SqlType::UniqueIdentifier => 36,
        SqlType::Xml => 241,
        // CLR user-defined types share system type 240 in `sys.types`.
        SqlType::Geography => 240,
    }
}

fn numeric_shape(data_type: SqlType) -> (Option<u8>, u8) {
    match data_type {
        SqlType::TinyInt => (Some(3), 0),
        SqlType::SmallInt => (Some(5), 0),
        SqlType::Int => (Some(10), 0),
        SqlType::BigInt => (Some(19), 0),
        SqlType::Bit => (Some(1), 0),
        SqlType::Decimal { precision, scale } => (Some(precision), scale),
        SqlType::Money => (Some(19), 4),
        SqlType::SmallMoney => (Some(10), 4),
        SqlType::Float => (Some(53), 0),
        SqlType::Real => (Some(24), 0),
        _ => (None, 0),
    }
}

fn numeric_scale(data_type: SqlType) -> SqlValue {
    match data_type {
        SqlType::TinyInt
        | SqlType::SmallInt
        | SqlType::Int
        | SqlType::BigInt
        | SqlType::Bit
        | SqlType::Float
        | SqlType::Real => SqlValue::Int(0),
        SqlType::Decimal { scale, .. } => SqlValue::Int(i32::from(scale)),
        SqlType::Money | SqlType::SmallMoney => SqlValue::Int(4),
        _ => SqlValue::Null,
    }
}

fn datetime_precision(data_type: SqlType) -> SqlValue {
    match data_type {
        SqlType::Date => SqlValue::Int(0),
        SqlType::Time { scale } | SqlType::DateTime2 { scale } => SqlValue::Int(i32::from(scale)),
        SqlType::DateTime => SqlValue::Int(3),
        SqlType::SmallDateTime => SqlValue::Int(0),
        _ => SqlValue::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::table::TableColumn;

    fn database() -> Database {
        let mut database = Database::new("demo");
        let mut table = Table::new(
            "dbo",
            "widget",
            vec![
                TableColumn::not_null("widget_id", SqlType::Int).with_identity(
                    crate::ir::Identity {
                        seed: 1,
                        increment: 1,
                    },
                ),
                TableColumn::not_null("widget_name", SqlType::VarChar { length: 64 }),
                TableColumn::nullable("created_at", SqlType::DateTime)
                    .with_default(crate::ir::Expr::Literal(SqlValue::Int(0))),
            ],
        );
        table.push_row(vec![
            SqlValue::Int(1),
            SqlValue::String("a".to_owned()),
            SqlValue::Null,
        ]);
        database.insert_table(table);
        database
    }

    #[test]
    fn sys_columns_reports_identity_and_width() {
        let source = source(&database(), "SYS.COLUMNS").expect("sys.columns exists");
        assert_eq!(source.rows.len(), 3);
        assert_eq!(source.rows[0][1], SqlValue::String("widget_id".to_owned()));
        assert_eq!(source.rows[0][8], SqlValue::Bit(false));
        assert_eq!(source.rows[0][9], SqlValue::Bit(true));
        assert_eq!(source.rows[1][5], SqlValue::SmallInt(64));
    }

    #[test]
    fn sys_types_lists_each_declared_type_once() {
        let source = source(&database(), "sys.types").expect("sys.types exists");
        assert_eq!(source.rows.len(), 3, "{:?}", source.rows);
        let names: Vec<&SqlValue> = source.rows.iter().map(|row| &row[0]).collect();
        assert!(names.contains(&&SqlValue::String("int".to_owned())));
        assert!(names.contains(&&SqlValue::String("varchar".to_owned())));
        assert!(names.contains(&&SqlValue::String("datetime".to_owned())));
    }

    #[test]
    fn information_schema_reports_base_type_names() {
        let source = source(&database(), "information_schema.COLUMNS").expect("view exists");
        assert_eq!(source.rows.len(), 3);
        assert_eq!(source.rows[1][7], SqlValue::String("varchar".to_owned()));
        assert_eq!(source.rows[1][8], SqlValue::Int(64));
        assert_eq!(source.rows[2][7], SqlValue::String("datetime".to_owned()));
        assert_eq!(source.rows[2][12], SqlValue::Int(3));
    }
}
