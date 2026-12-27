//! Applies DDL statements to the catalog.
//!
//! Parsing happens in [`crate::frontend`]; this module only builds catalog
//! objects from the IR. Every unsupported construct is rejected here or in the
//! adapter with Msg 51000 naming it, so a schema script cannot silently load a
//! shape noelle does not model.

use noelle_types::{SqlType, SqlValue};

use crate::error::EngineError;
use crate::ir;

use super::Database;
use super::routine::{Routine, RoutineKind, RoutineParameter};
use super::table::{CheckConstraint, ForeignKey, Index, KeyConstraint, Table, TableColumn};
use super::trigger::{Trigger, TriggerEvent, TriggerEvents};
use super::view::View;

/// Builds one base table from a `CREATE TABLE` statement.
pub(crate) fn build_table(create: &ir::CreateTable, line: u32) -> Result<Table, EngineError> {
    let (schema, name) = split_object_name(&create.name, line)?;
    let mut columns = Vec::with_capacity(create.columns.len());
    let mut column_primary_key = Vec::new();
    let mut column_uniques = Vec::new();
    let mut column_foreign_keys = Vec::new();
    let mut column_checks = Vec::new();
    for definition in &create.columns {
        let nullable = definition.nullable.unwrap_or(true);
        let mut column = TableColumn {
            name: definition.name.clone(),
            declared_numeric: definition.declared_numeric,
            data_type: definition.data_type,
            is_numeric: definition.is_numeric,
            nullable,
            identity: definition.identity,
            default: definition.default.clone(),
            default_constraint: definition.default_constraint.clone(),
        };
        if definition.primary_key {
            column_primary_key.push((column.name.clone(), definition.primary_key_name.clone()));
            column.nullable = false;
        }
        if definition.unique {
            column_uniques.push(KeyConstraint {
                name: Some(
                    definition
                        .unique_name
                        .clone()
                        .unwrap_or_else(|| format!("UQ_{name}_{}", column.name)),
                ),
                columns: vec![column.name.clone()],
                clustered: false,
            });
        }
        if let Some(reference) = &definition.references {
            column_foreign_keys.push(ForeignKey {
                name: Some(format!("FK_{name}_{}", column.name)),
                columns: vec![column.name.clone()],
                referenced_table: reference.table.clone(),
                referenced_columns: reference.referenced_columns.clone(),
                on_delete_cascade: reference.on_delete_cascade,
                on_update_cascade: reference.on_update_cascade,
            });
        }
        for (check_idx, (check_name, expr)) in definition.checks.iter().enumerate() {
            let check_name = check_name.clone().unwrap_or_else(|| {
                if check_idx == 0 {
                    format!("CK_{name}_{}", column.name)
                } else {
                    format!("CK_{name}_{}_{}", column.name, check_idx + 1)
                }
            });
            column_checks.push(CheckConstraint {
                name: check_name,
                column: Some(column.name.clone()),
                expr: expr.clone(),
            });
        }
        columns.push(column);
    }

    let mut table = Table::new(schema, name.clone(), columns);
    let mut table_primary_key = None;
    for constraint in &create.constraints {
        match &constraint.kind {
            ir::TableConstraintKind::PrimaryKey { columns } => {
                if table_primary_key.is_some() {
                    return Err(EngineError::unsupported(
                        "more than one PRIMARY KEY constraint",
                        line,
                    ));
                }
                table_primary_key = Some(KeyConstraint {
                    name: constraint.name.clone(),
                    columns: columns.clone(),
                    clustered: true,
                });
            }
            ir::TableConstraintKind::Unique { columns } => table.uniques.push(KeyConstraint {
                name: constraint.name.clone(),
                columns: columns.clone(),
                clustered: false,
            }),
            ir::TableConstraintKind::ForeignKey(reference) => {
                table.foreign_keys.push(ForeignKey {
                    name: constraint.name.clone(),
                    columns: reference.columns.clone(),
                    referenced_table: reference.table.clone(),
                    referenced_columns: reference.referenced_columns.clone(),
                    on_delete_cascade: reference.on_delete_cascade,
                    on_update_cascade: reference.on_update_cascade,
                });
            }
            ir::TableConstraintKind::Check(expr) => {
                let check_name = constraint
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("CK_{name}_{}", table.checks.len() + 1));
                table.checks.push(CheckConstraint {
                    name: check_name,
                    column: None,
                    expr: expr.clone(),
                });
            }
        }
    }

    let primary_key = match (column_primary_key.is_empty(), table_primary_key) {
        (true, None) => None,
        (false, None) => {
            let named = column_primary_key.iter().find_map(|(_, name)| name.clone());
            Some(KeyConstraint {
                name: Some(named.unwrap_or_else(|| format!("PK_{name}"))),
                columns: column_primary_key
                    .into_iter()
                    .map(|(column, _)| column)
                    .collect(),
                clustered: true,
            })
        }
        (true, Some(primary_key)) => Some(primary_key),
        (false, Some(_)) => {
            return Err(EngineError::unsupported(
                "more than one PRIMARY KEY constraint",
                line,
            ));
        }
    };
    if let Some(primary_key) = &primary_key {
        for column_name in &primary_key.columns {
            let Some(index) = table.column_index(column_name) else {
                return Err(EngineError::invalid_object(column_name, line));
            };
            table.columns[index].nullable = false;
        }
    }
    table.primary_key = primary_key;
    table.uniques.extend(column_uniques);
    table.foreign_keys.extend(column_foreign_keys);
    table.checks.extend(column_checks);
    Ok(table)
}

/// Builds and inserts one base table.
pub(crate) fn create_table(
    database: &mut Database,
    create: &ir::CreateTable,
    line: u32,
) -> Result<(), EngineError> {
    if create.temporary {
        return Err(EngineError::unsupported(
            "temporary table in CREATE TABLE",
            line,
        ));
    }
    let table = build_table(create, line)?;
    if database.table(&table.qualified_name()).is_some()
        || database.view(&table.qualified_name()).is_some()
        || database.sequence(&table.qualified_name()).is_some()
    {
        return Err(EngineError::new(
            2714,
            16,
            1,
            format!(
                "There is already an object named '{}' in the database.",
                table.name
            ),
            line,
        ));
    }
    database.insert_table(table);
    Ok(())
}

/// Adds a secondary index to an existing table.
pub(crate) fn create_index(
    database: &mut Database,
    create: &ir::CreateIndex,
    line: u32,
) -> Result<(), EngineError> {
    let Some(table) = database.table_mut(&create.table) else {
        return Err(EngineError::invalid_object(&create.table, line));
    };
    add_index(table, create, line)
}

/// Removes a named index from a table.
pub(crate) fn drop_index(
    database: &mut Database,
    drop: &ir::DropIndex,
    line: u32,
) -> Result<(), EngineError> {
    let Some(table) = database.table_mut(&drop.table) else {
        if drop.if_exists {
            return Ok(());
        }
        return Err(EngineError::invalid_object(&drop.table, line));
    };
    let before = table.indexes.len();
    table
        .indexes
        .retain(|index| !index.name.eq_ignore_ascii_case(&drop.name));
    if table.indexes.len() == before && !drop.if_exists {
        return Err(EngineError::new(
            3701,
            11,
            1,
            format!(
                "Cannot drop the index '{}', because it does not exist or you do not have permission.",
                drop.name
            ),
            line,
        ));
    }
    Ok(())
}

/// Adds one index to a table, replacing an index the same name.
pub(crate) fn add_index(
    table: &mut Table,
    create: &ir::CreateIndex,
    line: u32,
) -> Result<(), EngineError> {
    for column in create.columns.iter().chain(&create.include) {
        if table.column_index(column).is_none() {
            return Err(EngineError::invalid_object(column, line));
        }
    }
    if create.unique && create.filter.is_some() {
        // A filtered unique index only constrains matching rows. Enforcing it
        // over every row would reject valid inserts, so it stays unsupported.
        return Err(EngineError::unsupported("UNIQUE filtered index", line));
    }
    let index = Index {
        name: create.name.clone(),
        columns: create.columns.clone(),
        include: create.include.clone(),
        unique: create.unique,
        filter: create.filter.clone(),
    };
    table.indexes.retain(|existing| existing.name != index.name);
    table.indexes.push(index);
    Ok(())
}

/// Applies `ALTER TABLE … ADD` to a base table.
pub(crate) fn alter_table(
    database: &mut Database,
    alter: &ir::AlterTable,
    line: u32,
) -> Result<(), EngineError> {
    let Some(table) = database.table_mut(&alter.table) else {
        return Err(EngineError::invalid_object(&alter.table, line));
    };
    add_columns(table, &alter.columns, line)?;
    for altered in &alter.alter_columns {
        let Some(index) = table.column_index(&altered.name) else {
            return Err(EngineError::new(
                207,
                16,
                1,
                format!("Invalid column name '{}'.", altered.name),
                line,
            ));
        };
        table.columns[index].data_type = altered.data_type;
        if let Some(nullable) = altered.nullable {
            table.columns[index].nullable = nullable;
        }
    }
    add_constraints(table, &alter.constraints, line)?;
    for default in &alter.defaults {
        let Some(index) = table.column_index(&default.column) else {
            return Err(EngineError::new(
                207,
                16,
                1,
                format!("Invalid column name '{}'.", default.column),
                line,
            ));
        };
        table.columns[index].default = Some(default.value.clone());
        table.columns[index].default_constraint = Some(default.name.clone());
    }
    for drop in &alter.drops {
        match drop {
            ir::AlterTableDrop::Constraint(name) => drop_constraint(table, name, line)?,
            ir::AlterTableDrop::Column { name, if_exists } => {
                drop_column(table, name, *if_exists, line)?;
            }
        }
    }
    Ok(())
}

/// `ALTER TABLE … DROP CONSTRAINT`: a default, key or foreign-key constraint
/// by the name it was declared with.
fn drop_constraint(table: &mut Table, name: &str, line: u32) -> Result<(), EngineError> {
    let wanted = crate::catalog::normalize(name);
    if let Some(column) = table.columns.iter_mut().find(|column| {
        column
            .default_constraint
            .as_deref()
            .is_some_and(|constraint| crate::catalog::normalize(constraint) == wanted)
    }) {
        column.default = None;
        column.default_constraint = None;
        return Ok(());
    }
    if table.primary_key.as_ref().is_some_and(|constraint| {
        constraint
            .name
            .as_deref()
            .is_some_and(|constraint| crate::catalog::normalize(constraint) == wanted)
    }) {
        table.primary_key = None;
        return Ok(());
    }
    let before = table.uniques.len();
    table.uniques.retain(|constraint| {
        constraint
            .name
            .as_deref()
            .is_none_or(|constraint| crate::catalog::normalize(constraint) != wanted)
    });
    if table.uniques.len() != before {
        return Ok(());
    }
    let before = table.foreign_keys.len();
    table.foreign_keys.retain(|constraint| {
        constraint
            .name
            .as_deref()
            .is_none_or(|constraint| crate::catalog::normalize(constraint) != wanted)
    });
    if table.foreign_keys.len() != before {
        return Ok(());
    }
    let before = table.checks.len();
    table
        .checks
        .retain(|constraint| crate::catalog::normalize(&constraint.name) != wanted);
    if table.checks.len() != before {
        return Ok(());
    }
    Err(EngineError::unsupported(
        format!("DROP CONSTRAINT '{name}' that the catalog does not hold"),
        line,
    ))
}

/// `ALTER TABLE … DROP COLUMN`. A column a constraint or index depends on
/// cannot be dropped (Msg 5074), which is also what SQL Server reports.
fn drop_column(
    table: &mut Table,
    name: &str,
    if_exists: bool,
    line: u32,
) -> Result<(), EngineError> {
    let Some(index) = table.column_index(name) else {
        if if_exists {
            return Ok(());
        }
        return Err(EngineError::new(
            207,
            16,
            1,
            format!("Invalid column name '{name}'."),
            line,
        ));
    };
    let column_name = table.columns[index].name.clone();
    if let Some(constraint) = &table.columns[index].default_constraint {
        return Err(EngineError::dependent_column(
            constraint,
            &column_name,
            line,
        ));
    }
    if table.columns.len() == 1 {
        return Err(EngineError::unsupported(
            format!("DROP COLUMN '{column_name}' from a table with one column"),
            line,
        ));
    }
    let dependencies: Vec<String> = table
        .primary_key
        .iter()
        .map(|constraint| constraint.name.clone().unwrap_or_default())
        .chain(
            table
                .uniques
                .iter()
                .map(|constraint| constraint.name.clone().unwrap_or_default()),
        )
        .chain(table.indexes.iter().map(|index| index.name.clone()))
        .chain(
            table
                .foreign_keys
                .iter()
                .map(|constraint| constraint.name.clone().unwrap_or_default()),
        )
        .collect();
    let referenced = table
        .primary_key
        .iter()
        .map(|constraint| &constraint.columns)
        .chain(table.uniques.iter().map(|constraint| &constraint.columns))
        .chain(table.indexes.iter().map(|index| &index.columns))
        .chain(
            table
                .foreign_keys
                .iter()
                .map(|constraint| &constraint.columns),
        )
        .any(|columns| {
            columns.iter().any(|column| {
                crate::catalog::normalize(column) == crate::catalog::normalize(&column_name)
            })
        });
    if referenced {
        let object = dependencies
            .first()
            .cloned()
            .unwrap_or_else(|| table.name.clone());
        return Err(EngineError::dependent_column(&object, &column_name, line));
    }
    if let Some(check) = table.checks.iter().find(|check| {
        check.column.as_deref().is_some_and(|col| {
            crate::catalog::normalize(col) == crate::catalog::normalize(&column_name)
        }) || expr_references_column(&check.expr, &column_name)
    }) {
        return Err(EngineError::dependent_column(
            &check.name,
            &column_name,
            line,
        ));
    }
    table.columns.remove(index);
    for row in &mut table.rows {
        row.remove(index);
    }
    Ok(())
}

/// Adds columns to an existing table, backfilling existing rows with the
/// declared default.
///
/// SQL Server refuses a `NOT NULL` column without a default on a table that
/// already has rows (Msg 4901), because it cannot invent a value.
fn add_columns(
    table: &mut Table,
    columns: &[ir::ColumnDefinition],
    line: u32,
) -> Result<(), EngineError> {
    for column in columns {
        if table.column_index(&column.name).is_some() {
            return Err(EngineError::new(
                2705,
                16,
                1,
                format!(
                    "Column names in each table must be unique. Column name '{}' in table '{}' \
                     is specified more than once.",
                    column.name, table.name
                ),
                line,
            ));
        }
        let nullable = column.nullable.unwrap_or(true);
        let col_index = table.columns.len();
        if let Some(identity) = column.identity {
            let mut next = identity.seed;
            let mut last = None;
            for row in &mut table.rows {
                let value = match column.data_type {
                    SqlType::TinyInt => SqlValue::TinyInt(u8::try_from(next).unwrap_or(u8::MAX)),
                    SqlType::SmallInt => {
                        SqlValue::SmallInt(i16::try_from(next).unwrap_or(i16::MAX))
                    }
                    SqlType::Int => SqlValue::Int(i32::try_from(next).unwrap_or(i32::MAX)),
                    SqlType::BigInt => SqlValue::BigInt(next),
                    SqlType::Decimal { .. } => SqlValue::Decimal(rust_decimal::Decimal::from(next)),
                    _ => SqlValue::BigInt(next),
                };
                row.push(value);
                last = Some(next);
                next = next.saturating_add(identity.increment);
            }
            table.columns.push(TableColumn {
                name: column.name.clone(),
                data_type: column.data_type,
                is_numeric: column.is_numeric,
                declared_numeric: column.declared_numeric,
                nullable,
                identity: column.identity,
                default: column.default.clone(),
                default_constraint: column.default_constraint.clone(),
            });
            if let Some(last) = last {
                table.observe_identity(col_index, last);
            }
        } else {
            let backfill = match (&column.default, nullable, table.rows.is_empty()) {
                (Some(default), _, _) => constant_value(default).ok_or_else(|| {
                    EngineError::unsupported(
                        format!("ALTER TABLE ADD COLUMN DEFAULT {}", default.display_name()),
                        line,
                    )
                })?,
                (None, false, false) => {
                    return Err(EngineError::new(
                        4901,
                        16,
                        1,
                        format!(
                            "ALTER TABLE only allows columns to be added that can contain nulls, \
                             or have a DEFAULT definition specified, or the column being added is an \
                             identity or timestamp column, or alternatively if none of the previous \
                             conditions are satisfied the table must be empty to allow addition of \
                             this column. Column '{}' cannot be added to non-empty table '{}' \
                             because it does not satisfy these conditions.",
                            column.name, table.name
                        ),
                        line,
                    ));
                }
                (None, _, _) => SqlValue::Null,
            };
            for row in &mut table.rows {
                row.push(backfill.clone());
            }
            table.columns.push(TableColumn {
                name: column.name.clone(),
                data_type: column.data_type,
                is_numeric: column.is_numeric,
                declared_numeric: column.declared_numeric,
                nullable,
                identity: column.identity,
                default: column.default.clone(),
                default_constraint: column.default_constraint.clone(),
            });
        }
        if column.primary_key || column.unique {
            let kind = if column.primary_key {
                ir::TableConstraintKind::PrimaryKey {
                    columns: vec![column.name.clone()],
                }
            } else {
                ir::TableConstraintKind::Unique {
                    columns: vec![column.name.clone()],
                }
            };
            add_constraints(table, &[ir::TableConstraint { name: None, kind }], line)?;
        }
        for (check_idx, (check_name, expr)) in column.checks.iter().enumerate() {
            let check_name = check_name.clone().unwrap_or_else(|| {
                if check_idx == 0 {
                    format!("CK_{}_{}", table.name, column.name)
                } else {
                    format!("CK_{}_{}_{}", table.name, column.name, check_idx + 1)
                }
            });
            table.checks.push(CheckConstraint {
                name: check_name,
                column: Some(column.name.clone()),
                expr: expr.clone(),
            });
        }
    }
    Ok(())
}

/// The value an `ALTER TABLE … ADD` default gives existing rows. Only
/// constants are supported: the catalog cannot evaluate a query, and a
/// migration default is a fixed value.
fn constant_value(expr: &ir::Expr) -> Option<SqlValue> {
    match expr {
        ir::Expr::Literal(value) => Some(value.clone()),
        ir::Expr::Unary {
            op: ir::UnaryOp::Negate,
            expr,
        } => match constant_value(expr)? {
            SqlValue::Int(value) => Some(SqlValue::Int(value.checked_neg()?)),
            SqlValue::BigInt(value) => Some(SqlValue::BigInt(value.checked_neg()?)),
            SqlValue::SmallInt(value) => Some(SqlValue::SmallInt(value.checked_neg()?)),
            SqlValue::TinyInt(value) => Some(SqlValue::TinyInt(value)),
            SqlValue::Decimal(value) => Some(SqlValue::Decimal(-value)),
            SqlValue::Float(value) => Some(SqlValue::Float(-value)),
            SqlValue::Real(value) => Some(SqlValue::Real(-value)),
            other => Some(other),
        },
        _ => None,
    }
}

/// Adds primary-key and unique constraints to an existing table.
///
/// Primary-key columns become `NOT NULL`, which is what SQL Server does when
/// the constraint is created. Existing rows are not re-checked: schema scripts
/// declare constraints on empty tables, and a temp table that already holds a
/// duplicate is the caller's problem on the next write.
pub(crate) fn add_constraints(
    table: &mut Table,
    constraints: &[ir::TableConstraint],
    line: u32,
) -> Result<(), EngineError> {
    for constraint in constraints {
        match &constraint.kind {
            ir::TableConstraintKind::PrimaryKey { columns } => {
                if table.primary_key.is_some() {
                    return Err(EngineError::unsupported(
                        "more than one PRIMARY KEY constraint",
                        line,
                    ));
                }
                check_constraint_columns(table, columns, line)?;
                for column in columns {
                    if let Some(index) = table.column_index(column) {
                        table.columns[index].nullable = false;
                    }
                }
                table.primary_key = Some(KeyConstraint {
                    name: constraint
                        .name
                        .clone()
                        .or_else(|| Some(format!("PK_{}", table.name))),
                    columns: columns.clone(),
                    clustered: true,
                });
            }
            ir::TableConstraintKind::Unique { columns } => {
                check_constraint_columns(table, columns, line)?;
                table.uniques.push(KeyConstraint {
                    name: constraint
                        .name
                        .clone()
                        .or_else(|| Some(format!("UQ_{}_{}", table.name, columns.join("_")))),
                    columns: columns.clone(),
                    clustered: false,
                });
            }
            ir::TableConstraintKind::ForeignKey(reference) => {
                check_constraint_columns(table, &reference.columns, line)?;
                if reference.columns.len() != reference.referenced_columns.len() {
                    return Err(EngineError::new(
                        177,
                        16,
                        1,
                        "The number of columns in the referencing column list does not match \
                         the number of columns in the referenced column list.",
                        line,
                    ));
                }
                table.foreign_keys.push(ForeignKey {
                    name: constraint.name.clone(),
                    columns: reference.columns.clone(),
                    referenced_table: reference.table.clone(),
                    referenced_columns: reference.referenced_columns.clone(),
                    on_delete_cascade: reference.on_delete_cascade,
                    on_update_cascade: reference.on_update_cascade,
                });
            }
            ir::TableConstraintKind::Check(expr) => {
                let check_name = constraint
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("CK_{}_{}", table.name, table.checks.len() + 1));
                table.checks.push(CheckConstraint {
                    name: check_name,
                    column: None,
                    expr: expr.clone(),
                });
            }
        }
    }
    Ok(())
}

fn check_constraint_columns(
    table: &Table,
    columns: &[String],
    line: u32,
) -> Result<(), EngineError> {
    for column in columns {
        if table.column_index(column).is_none() {
            // Msg 1911: the column is not in the target table.
            return Err(EngineError::new(
                1911,
                16,
                1,
                format!("Column name '{column}' does not exist in the target table or view."),
                line,
            ));
        }
    }
    Ok(())
}

/// Stores or replaces a view.
pub(crate) fn create_view(
    database: &mut Database,
    create: &ir::CreateView,
    line: u32,
) -> Result<(), EngineError> {
    let (schema, name) = split_object_name(&create.name, line)?;
    if !create.or_alter && (database.table(&name).is_some() || database.sequence(&name).is_some()) {
        return Err(EngineError::new(
            2714,
            16,
            1,
            format!("There is already an object named '{name}' in the database."),
            line,
        ));
    }
    database.insert_view(View {
        schema,
        name,
        columns: create.columns.clone(),
        query: create.query.clone(),
    });
    Ok(())
}

/// Stores or replaces a stored procedure.
pub(crate) fn create_procedure(
    database: &mut Database,
    procedure: &ir::Procedure,
    line: u32,
) -> Result<(), EngineError> {
    let (schema, name) = split_routine_name(procedure.schema.as_deref(), &procedure.name, line)?;
    database.insert_routine(Routine {
        schema,
        name,
        parameters: procedure.parameters.iter().map(routine_parameter).collect(),
        returns: None,
        body: procedure.body.clone(),
        kind: RoutineKind::Procedure,
    });
    Ok(())
}

/// Stores or replaces a scalar function.
pub(crate) fn create_function(
    database: &mut Database,
    function: &ir::Function,
    line: u32,
) -> Result<(), EngineError> {
    let (schema, name) = split_routine_name(function.schema.as_deref(), &function.name, line)?;
    database.insert_routine(Routine {
        schema,
        name,
        parameters: function.parameters.iter().map(routine_parameter).collect(),
        returns: Some(function.returns),
        body: function.body.clone(),
        kind: RoutineKind::ScalarFunction,
    });
    Ok(())
}

/// Stores or replaces a DML trigger.
///
/// The trigger's target table must already exist: a schema script declares
/// tables before the triggers attached to them. `CREATE` and `ALTER` share this
/// path, so redefining a trigger replaces its previous body.
pub(crate) fn create_trigger(
    database: &mut Database,
    trigger: &ir::Trigger,
    line: u32,
) -> Result<(), EngineError> {
    let (schema, name) = split_routine_name(trigger.schema.as_deref(), &trigger.name, line)?;
    let Some(table) = database.object_key(&trigger.table) else {
        return Err(EngineError::invalid_object(&trigger.table, line));
    };
    let target_exists = match trigger.timing {
        ir::TriggerTiming::After => database.table(&table).is_some(),
        ir::TriggerTiming::InsteadOf => {
            database.table(&table).is_some() || database.view(&table).is_some()
        }
    };
    if !target_exists {
        return Err(EngineError::invalid_object(&trigger.table, line));
    }
    if trigger.timing == ir::TriggerTiming::InsteadOf {
        // SQL Server allows one INSTEAD OF trigger per event, and forbids
        // DELETE/UPDATE ones on a table whose FK cascades: the trigger and the
        // cascade would both try to decide the child rows.
        if let Some(target) = database.table(&table)
            && (trigger.delete || trigger.update)
            && target
                .foreign_keys
                .iter()
                .any(|key| key.on_delete_cascade || key.on_update_cascade)
        {
            return Err(EngineError::new(
                2113,
                16,
                1,
                format!(
                    "Cannot create INSTEAD OF DELETE or INSTEAD OF UPDATE TRIGGER \
                     '{name}' on table '{}'. This is because the table has a FOREIGN \
                     KEY with cascading DELETE or UPDATE.",
                    trigger.table
                ),
                line,
            ));
        }
        let new_key = format!("{}.{}", schema.to_lowercase(), name.to_lowercase());
        for (event, enabled, label) in [
            (TriggerEvent::Insert, trigger.insert, "INSERT"),
            (TriggerEvent::Update, trigger.update, "UPDATE"),
            (TriggerEvent::Delete, trigger.delete, "DELETE"),
        ] {
            if !enabled {
                continue;
            }
            let duplicate = database
                .instead_of_triggers_for(&trigger.table, event)
                .into_iter()
                .any(|existing| existing.qualified_name().to_lowercase() != new_key);
            if duplicate {
                return Err(EngineError::new(
                    2111,
                    16,
                    1,
                    format!(
                        "Cannot create trigger '{name}' on table '{}' because an \
                         INSTEAD OF {label} trigger already exists on this object.",
                        trigger.table
                    ),
                    line,
                ));
            }
        }
    }
    database.insert_trigger(Trigger {
        disabled: false,
        schema,
        name,
        table,
        timing: trigger.timing,
        events: TriggerEvents {
            insert: trigger.insert,
            update: trigger.update,
            delete: trigger.delete,
        },
        body: trigger.body.clone(),
    });
    Ok(())
}

fn routine_parameter(parameter: &ir::Parameter) -> RoutineParameter {
    RoutineParameter {
        name: parameter.name.clone(),
        data_type: parameter.data_type,
        output: parameter.output,
        default: parameter.default.clone(),
        table: parameter.table,
    }
}

/// Removes the objects named by a `DROP` statement.
pub(crate) fn drop_object(
    database: &mut Database,
    drop: &ir::Drop,
    line: u32,
) -> Result<(), EngineError> {
    for name in &drop.names {
        if matches!(drop.object, ir::DropObject::Sequence)
            && let Some(table) = database.tables().find(|table| {
                table.columns.iter().any(|column| {
                    column
                        .default
                        .as_ref()
                        .is_some_and(|default| expr_references_sequence(default, name))
                })
            })
        {
            return Err(EngineError::new(
                37_29,
                16,
                1,
                format!(
                    "Cannot drop sequence '{name}' because it is being referenced by object '{}'.",
                    table.name
                ),
                line,
            ));
        }
        let removed = match drop.object {
            ir::DropObject::Table => database.remove_table(name),
            ir::DropObject::View => database.remove_view(name),
            ir::DropObject::Procedure | ir::DropObject::Function => database.remove_routine(name),
            ir::DropObject::Trigger => database.remove_trigger(name),
            ir::DropObject::Sequence => database.remove_sequence(name),
        };
        if !removed && !drop.if_exists {
            return Err(EngineError::new(
                3701,
                11,
                1,
                format!(
                    "Cannot drop the {} '{}', because it does not exist or you do not have permission.",
                    drop.object.display_name(),
                    name
                ),
                line,
            ));
        }
    }
    Ok(())
}

/// Splits `schema.name`, defaulting to `dbo`. Three-part names are rejected:
/// the loader targets one database per session.
pub(crate) fn split_object_name(name: &str, line: u32) -> Result<(String, String), EngineError> {
    let parts: Vec<&str> = name.split('.').collect();
    match parts.as_slice() {
        [object] => Ok(("dbo".to_owned(), (*object).to_owned())),
        [schema, object] => Ok(((*schema).to_owned(), (*object).to_owned())),
        _ => Err(EngineError::unsupported(
            format!("three-part object name {name}"),
            line,
        )),
    }
}

fn split_routine_name(
    schema: Option<&str>,
    name: &str,
    line: u32,
) -> Result<(String, String), EngineError> {
    match schema {
        Some(schema) => split_object_name(&format!("{schema}.{name}"), line),
        None => split_object_name(name, line),
    }
}

/// Whether `expr` names the sequence `target`. A default constraint is the
/// only schema object that may hold `NEXT VALUE FOR`, so this walker only
/// needs the expression forms a default can contain.
fn expr_references_sequence(expr: &ir::Expr, target: &str) -> bool {
    let target = crate::catalog::normalize(target)
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_owned();
    let matches_name = |name: &str| {
        crate::catalog::normalize(name)
            .rsplit('.')
            .next()
            .is_some_and(|last| last == target)
    };
    match expr {
        ir::Expr::NextValueFor(name) => matches_name(name),
        ir::Expr::Unary { expr, .. }
        | ir::Expr::Cast { expr, .. }
        | ir::Expr::TryCast { expr, .. }
        | ir::Expr::Convert { expr, .. }
        | ir::Expr::Collate { expr, .. }
        | ir::Expr::XmlValue { expr, .. }
        | ir::Expr::IsNull { expr, .. } => expr_references_sequence(expr, target.as_str()),
        ir::Expr::Binary { left, right, .. } => {
            expr_references_sequence(left, &target) || expr_references_sequence(right, &target)
        }
        ir::Expr::Function { args, .. } => args
            .iter()
            .any(|arg| expr_references_sequence(arg, &target)),
        ir::Expr::MethodCall { receiver, args, .. } => {
            expr_references_sequence(receiver, &target)
                || args
                    .iter()
                    .any(|arg| expr_references_sequence(arg, &target))
        }
        ir::Expr::GeographyPoint { lat, lon, srid } => {
            expr_references_sequence(lat, &target)
                || expr_references_sequence(lon, &target)
                || expr_references_sequence(srid, &target)
        }
        ir::Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_sequence(expr, &target)
                || expr_references_sequence(low, &target)
                || expr_references_sequence(high, &target)
        }
        ir::Expr::InList { expr, list, .. } => {
            expr_references_sequence(expr, &target)
                || list
                    .iter()
                    .any(|item| expr_references_sequence(item, &target))
        }
        ir::Expr::Like { expr, pattern, .. } => {
            expr_references_sequence(expr, &target) || expr_references_sequence(pattern, &target)
        }
        ir::Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|op| expr_references_sequence(op, &target))
                || conditions.iter().any(|(when, then)| {
                    expr_references_sequence(when, &target)
                        || expr_references_sequence(then, &target)
                })
                || else_result
                    .as_deref()
                    .is_some_and(|el| expr_references_sequence(el, &target))
        }
        _ => false,
    }
}

/// Whether `expr` mentions `column` (case-insensitively, ignoring brackets).
fn expr_references_column(expr: &ir::Expr, column: &str) -> bool {
    let target = crate::catalog::normalize(column);
    match expr {
        ir::Expr::Identifier(name) => crate::catalog::normalize(name) == target,
        ir::Expr::CompoundIdentifier(parts) => parts
            .last()
            .is_some_and(|name| crate::catalog::normalize(name) == target),
        ir::Expr::Unary { expr, .. }
        | ir::Expr::Cast { expr, .. }
        | ir::Expr::TryCast { expr, .. }
        | ir::Expr::Convert { expr, .. }
        | ir::Expr::Collate { expr, .. }
        | ir::Expr::XmlValue { expr, .. }
        | ir::Expr::IsNull { expr, .. }
        | ir::Expr::InSubquery { expr, .. } => expr_references_column(expr, column),
        ir::Expr::Binary { left, right, .. } => {
            expr_references_column(left, column) || expr_references_column(right, column)
        }
        ir::Expr::Function { args, .. } => {
            args.iter().any(|arg| expr_references_column(arg, column))
        }
        ir::Expr::MethodCall { receiver, args, .. } => {
            expr_references_column(receiver, column)
                || args.iter().any(|arg| expr_references_column(arg, column))
        }
        ir::Expr::GeographyPoint { lat, lon, srid } => {
            expr_references_column(lat, column)
                || expr_references_column(lon, column)
                || expr_references_column(srid, column)
        }
        ir::Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_column(expr, column)
                || expr_references_column(low, column)
                || expr_references_column(high, column)
        }
        ir::Expr::InList { expr, list, .. } => {
            expr_references_column(expr, column)
                || list.iter().any(|item| expr_references_column(item, column))
        }
        ir::Expr::Like { expr, pattern, .. } => {
            expr_references_column(expr, column) || expr_references_column(pattern, column)
        }
        ir::Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|op| expr_references_column(op, column))
                || conditions.iter().any(|(when, then)| {
                    expr_references_column(when, column) || expr_references_column(then, column)
                })
                || else_result
                    .as_deref()
                    .is_some_and(|el| expr_references_column(el, column))
        }
        ir::Expr::Literal(_)
        | ir::Expr::Variable(_)
        | ir::Expr::Global(_)
        | ir::Expr::Star
        | ir::Expr::QualifiedWildcard(_)
        | ir::Expr::Identity { .. }
        | ir::Expr::Subquery(_)
        | ir::Expr::Exists { .. }
        | ir::Expr::NextValueFor(_) => false,
    }
}

impl ir::DropObject {
    fn display_name(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::View => "view",
            Self::Procedure => "procedure",
            Self::Function => "function",
            Self::Trigger => "trigger",
            Self::Sequence => "sequence",
        }
    }
}

/// Creates a new sequence object in `database`.
pub(crate) fn create_sequence(
    database: &mut Database,
    create: &ir::CreateSequence,
    line: u32,
) -> Result<(), EngineError> {
    let (schema, name) = split_object_name(&create.name, line)?;
    let qualified = format!("{schema}.{name}");
    if database.sequence(&qualified).is_some()
        || database.table(&qualified).is_some()
        || database.view(&qualified).is_some()
        || database.routine(&qualified).is_some()
    {
        return Err(EngineError::object_already_exists(&name, line));
    }
    let data_type = create.data_type.unwrap_or(SqlType::BigInt);
    let Some((type_min, type_max)) = super::Sequence::type_bounds(data_type) else {
        return Err(EngineError::new(
            11_701,
            16,
            1,
            format!("Sequence object '{qualified}' does not support data type {data_type:?}."),
            line,
        ));
    };
    let increment = create.increment_by.unwrap_or(1);
    if increment == 0 {
        return Err(EngineError::new(
            11_702,
            16,
            1,
            format!("The increment for sequence object '{qualified}' cannot be zero."),
            line,
        ));
    }
    let min_value = match create.min_value {
        Some(Some(value)) => value,
        Some(None) | None => type_min,
    };
    let max_value = match create.max_value {
        Some(Some(value)) => value,
        Some(None) | None => type_max,
    };
    if min_value < type_min || min_value > type_max {
        return Err(EngineError::new(
            11_704,
            16,
            1,
            format!(
                "The minimum value for sequence object '{qualified}' is out of range for its data type."
            ),
            line,
        ));
    }
    if max_value < type_min || max_value > type_max {
        return Err(EngineError::new(
            11_705,
            16,
            1,
            format!(
                "The maximum value for sequence object '{qualified}' is out of range for its data type."
            ),
            line,
        ));
    }
    if min_value >= max_value {
        return Err(EngineError::new(
            11_703,
            16,
            1,
            format!(
                "The minimum value for sequence object '{qualified}' must be less than its maximum value."
            ),
            line,
        ));
    }
    let start_value =
        create
            .start_with
            .unwrap_or(if increment > 0 { min_value } else { max_value });
    if start_value < min_value || start_value > max_value {
        return Err(EngineError::new(
            11_706,
            16,
            1,
            format!(
                "The start value for sequence object '{qualified}' must be between the minimum \
                 and maximum value of the sequence object."
            ),
            line,
        ));
    }
    let is_cycling = create.cycle.unwrap_or(false);
    let is_cached = create.cache.unwrap_or(false);
    database.insert_sequence(super::Sequence::new(
        schema,
        name,
        data_type,
        start_value,
        increment,
        min_value,
        max_value,
        is_cycling,
        is_cached,
    ));
    Ok(())
}

/// Modifies an existing sequence object in `database`.
pub(crate) fn alter_sequence(
    database: &mut Database,
    alter: &ir::AlterSequence,
    line: u32,
) -> Result<(), EngineError> {
    let Some(existing) = database.sequence(&alter.name).cloned() else {
        return Err(EngineError::invalid_object(&alter.name, line));
    };
    let qualified = existing.qualified_name();
    let Some((type_min, type_max)) = super::Sequence::type_bounds(existing.data_type) else {
        return Err(EngineError::new(
            11_701,
            16,
            1,
            format!("Sequence object '{qualified}' has an unsupported data type."),
            line,
        ));
    };
    let increment = alter.increment_by.unwrap_or(existing.increment);
    if increment == 0 {
        return Err(EngineError::new(
            11_702,
            16,
            1,
            format!("The increment for sequence object '{qualified}' cannot be zero."),
            line,
        ));
    }
    let min_value = match alter.min_value {
        Some(Some(value)) => value,
        Some(None) => type_min,
        None => existing.min_value,
    };
    let max_value = match alter.max_value {
        Some(Some(value)) => value,
        Some(None) => type_max,
        None => existing.max_value,
    };
    if min_value < type_min || min_value > type_max {
        return Err(EngineError::new(
            11_704,
            16,
            1,
            format!(
                "The minimum value for sequence object '{qualified}' is out of range for its data type."
            ),
            line,
        ));
    }
    if max_value < type_min || max_value > type_max {
        return Err(EngineError::new(
            11_705,
            16,
            1,
            format!(
                "The maximum value for sequence object '{qualified}' is out of range for its data type."
            ),
            line,
        ));
    }
    if min_value >= max_value {
        return Err(EngineError::new(
            11_703,
            16,
            1,
            format!(
                "The minimum value for sequence object '{qualified}' must be less than its maximum value."
            ),
            line,
        ));
    }
    let is_cycling = alter.cycle.unwrap_or(existing.is_cycling);
    let is_cached = alter.cache.unwrap_or(existing.is_cached);
    if let Some(restart) = alter.restart {
        let restart_value = restart.unwrap_or(existing.start_value);
        if restart_value < min_value || restart_value > max_value {
            return Err(EngineError::new(
                11_706,
                16,
                1,
                format!(
                    "The restart value for sequence object '{qualified}' must be between the \
                     minimum and maximum value of the sequence object."
                ),
                line,
            ));
        }
        existing.restart_runtime(restart_value);
    }
    // The new definition shares the runtime Arc with the old one: a rollback
    // restores the metadata but cannot rewind values already handed out.
    database.insert_sequence(existing.with_metadata(
        existing.start_value,
        increment,
        min_value,
        max_value,
        is_cycling,
        is_cached,
    ));
    Ok(())
}
