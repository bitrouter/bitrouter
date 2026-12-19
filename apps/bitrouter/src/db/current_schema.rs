//! Current declarative gateway schema and exact backend catalog validation.
use anyhow::{Context, Result, ensure};
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, QueryResult, Statement};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[path = "current_schema/catalog.rs"]
mod catalog;
#[path = "current_schema/definition.rs"]
mod definition;
#[path = "current_schema/sqlite.rs"]
mod sqlite;
#[cfg(test)]
#[path = "current_schema/tests.rs"]
mod tests;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    name: String,
    #[serde(default)]
    owned_only: bool,
    columns: Vec<Column>,
    primary: Vec<String>,
    unique: Vec<Vec<String>>,
    foreign: Vec<Foreign>,
    checks: Vec<String>,
    #[serde(default)]
    sqlite_checks: Vec<String>,
    #[serde(default)]
    owned_checks: Vec<String>,
    indexes: Vec<Index>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Column {
    name: String,
    kind: String,
    mysql_kind: Option<String>,
    sqlite_kind: Option<String>,
    #[serde(default)]
    owned_only: bool,
    nullable: bool,
    binary: bool,
    automatic: bool,
    default: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Foreign {
    columns: Vec<String>,
    table: String,
    references: Vec<String>,
    delete: String,
    update: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    name: String,
    columns: Vec<String>,
    unique: bool,
    #[serde(default)]
    owned_only: bool,
    #[serde(default)]
    mysql_prefixes: BTreeMap<String, u32>,
}
#[derive(Clone, Default)]
struct ObservedIndex {
    columns: Vec<String>,
    prefixes: Vec<Option<i64>>,
    unique: bool,
    primary: bool,
}
#[derive(Default)]
struct Constraint {
    kind: String,
    columns: Vec<String>,
    references: Vec<String>,
    table: String,
    delete: String,
    update: String,
    expression: String,
}
fn expected(backend: DatabaseBackend) -> Result<Vec<Table>> {
    let mut tables: Vec<Table> = serde_json::from_str(include_str!("current_schema/expected.json"))
        .context("invalid compiled current schema model")?;
    if backend == DatabaseBackend::MySql {
        tables.retain(|table| !table.owned_only);
        for table in &mut tables {
            table.columns.retain(|column| !column.owned_only);
            table.indexes.retain(|index| !index.owned_only);
        }
    } else {
        for table in &mut tables {
            table.checks.append(&mut table.owned_checks);
            if backend == DatabaseBackend::Sqlite {
                table.checks.append(&mut table.sqlite_checks);
            }
        }
    }
    Ok(tables)
}

#[cfg(all(test, feature = "db-postgres"))]
pub(crate) fn generic_postgres_statements(with_capacity: bool) -> Result<Vec<String>> {
    // The generic server profile excluded the native ownership projections.
    let mut tables = expected(DatabaseBackend::MySql)?;
    tables.retain(|table| table.name != crate::db::migration::sandbox_containers::TABLE);
    if !with_capacity {
        tables.retain(|table| table.name != crate::db::migration::capacity::TABLE);
    }
    definition::statements(DatabaseBackend::Postgres, tables)
}

/// Render fresh DDL from the same definition used by all catalog validators.
pub(super) fn statements(backend: DatabaseBackend) -> Result<Vec<String>> {
    definition::statements(backend, expected(backend)?)
}

/// Render one current table and its indexes. MySQL declares the indexes
/// inline, so one atomic statement creates the complete table there.
pub(super) fn table_statements(backend: DatabaseBackend, name: &str) -> Result<Vec<String>> {
    let table = expected(backend)?
        .into_iter()
        .find(|table| table.name == name)
        .context("unknown current table")?;
    definition::table_statements(backend, &table)
}

pub(crate) fn legacy_statements(backend: DatabaseBackend) -> Result<Vec<String>> {
    let mut tables = expected(backend)?;
    tables.retain(|t| {
        !matches!(
            t.name.as_str(),
            crate::db::migration::capacity::TABLE
                | crate::db::migration::named_executions::TABLE
                | crate::db::migration::execution_outputs::TABLE
                | crate::db::migration::reasoning_provenance::TABLE
                | crate::db::migration::sandbox_containers::TABLE
        )
    });
    definition::statements(backend, tables)
}

pub(super) async fn validate_sqlite_metadata(
    db: &impl ConnectionTrait,
    selected: Option<&[&str]>,
    format: super::sqlite_schema::Format,
) -> Result<()> {
    for table in expected(DatabaseBackend::Sqlite)? {
        if (format.legacy && table.name == crate::db::migration::capacity::TABLE)
            || format.lacks(&table.name)
        {
            continue;
        }
        if selected.is_none_or(|names| names.contains(&table.name.as_str())) {
            sqlite::validate(db, &table).await?;
        }
    }
    Ok(())
}

/// Validate all ordinary server tables before selecting current data.
///
/// # Errors
/// Rejects incomplete catalogs, altered constraints, identity collations,
/// mutation hooks, and nontransactional storage engines. Performs no writes.
pub(crate) async fn validate(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    validate_inner(db, false, false, false, false, false)
        .await
        .map_err(|error| DbErr::Custom(format!("incompatible current server schema: {error:#}")))
}
pub(crate) async fn validate_legacy(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    validate_inner(db, true, true, true, true, true)
        .await
        .map_err(|error| DbErr::Custom(format!("incompatible legacy server schema: {error:#}")))
}
pub(crate) async fn validate_pre_executions(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    validate_inner(db, false, true, true, true, true)
        .await
        .map_err(|error| {
            DbErr::Custom(format!(
                "incompatible pre-executions server schema: {error:#}"
            ))
        })
}
pub(crate) async fn validate_pre_output(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    validate_inner(db, false, false, false, true, true)
        .await
        .map_err(|error| DbErr::Custom(format!("incompatible pre-output server schema: {error:#}")))
}

pub(crate) async fn validate_pre_provenance(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    validate_inner(db, false, false, true, true, true)
        .await
        .map_err(|error| {
            DbErr::Custom(format!(
                "incompatible pre-provenance server schema: {error:#}"
            ))
        })
}
/// A MySQL pre-sandbox store may already hold the staged table, which must then match exactly.
pub(crate) async fn validate_pre_sandbox(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    validate_inner(db, false, false, false, false, true)
        .await
        .map_err(|error| {
            DbErr::Custom(format!("incompatible pre-sandbox server schema: {error:#}"))
        })
}
async fn rows(db: &impl ConnectionTrait, sql: &str) -> Result<Vec<QueryResult>> {
    let result = db
        .query_all(Statement::from_string(db.get_database_backend(), sql))
        .await?;
    ensure!(result.len() < 8193, "catalog exceeds current schema bound");
    Ok(result)
}
async fn validate_inner(
    db: &impl ConnectionTrait,
    legacy: bool,
    pre_executions: bool,
    pre_provenance: bool,
    pre_output: bool,
    pre_sandbox: bool,
) -> Result<()> {
    let backend = db.get_database_backend();
    ensure!(
        backend != DatabaseBackend::Sqlite,
        "server catalog required"
    );
    let mut expected = expected(backend)?;
    let tables = rows(db, catalog::tables(backend)).await?;
    let mut names = BTreeSet::new();
    for row in tables {
        let name: String = row.try_get("", "table_name")?;
        ensure!(names.insert(name.clone()), "duplicate catalog table");
        ensure!(
            row.try_get::<String>("", "compatible")? == "yes",
            "unsupported table storage or mutation hooks: {name}"
        );
    }
    if legacy
        && !(backend == DatabaseBackend::MySql
            && names.contains(crate::db::migration::capacity::TABLE))
    {
        expected.retain(|t| t.name != crate::db::migration::capacity::TABLE);
    }
    if pre_executions {
        expected.retain(|table| table.name != crate::db::migration::named_executions::TABLE);
    }
    if pre_output {
        expected.retain(|table| table.name != crate::db::migration::execution_outputs::TABLE);
    }
    if pre_provenance {
        expected.retain(|table| table.name != crate::db::migration::reasoning_provenance::TABLE);
    }
    // MySQL stages this table before its marker transaction, so an interrupted
    // upgrade retains it under the old marker. Other backends never do.
    if pre_sandbox
        && !(backend == DatabaseBackend::MySql
            && names.contains(crate::db::migration::sandbox_containers::TABLE))
    {
        expected.retain(|table| table.name != crate::db::migration::sandbox_containers::TABLE);
    }
    ensure!(
        expected.iter().all(|table| names.contains(&table.name)),
        "missing current table"
    );
    let optional_names = [
        "tenancy_provider_technical_facts",
        "tenancy_provider_technical_schema",
    ];
    let optional_present = optional_names
        .iter()
        .filter(|name| names.contains(**name))
        .count();
    let optional_tables = if optional_present == 0 {
        BTreeSet::new()
    } else {
        crate::db::migration::provider_technical::validate(db).await?;
        optional_names
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    };
    ensure!(
        names.len() == expected.len() + optional_tables.len()
            && optional_tables.iter().all(|name| names.contains(name)),
        "foreign table in single-instance server schema"
    );
    let mut columns: BTreeMap<String, Vec<QueryResult>> = BTreeMap::new();
    for row in rows(db, catalog::columns(backend)).await? {
        let table: String = row.try_get("", "table_name")?;
        if !optional_tables.contains(&table) {
            columns.entry(table).or_default().push(row);
        }
    }
    let mut indexes: BTreeMap<String, BTreeMap<String, ObservedIndex>> = BTreeMap::new();
    for row in rows(db, catalog::indexes(backend)).await? {
        let table: String = row.try_get("", "table_name")?;
        if optional_tables.contains(&table) {
            continue;
        }
        let name: String = row.try_get("", "index_name")?;
        ensure!(
            row.try_get::<String>("", "compatible")? == "yes",
            "unsupported index definition: {table}/{name}"
        );
        let index = indexes.entry(table).or_default().entry(name).or_default();
        index.unique = row.try_get::<String>("", "unique_value")? == "yes";
        index.primary = row.try_get::<String>("", "primary_value")? == "yes";
        index.columns.push(row.try_get("", "column_name")?);
        index.prefixes.push(row.try_get("", "prefix_length")?);
    }
    let mut constraints: BTreeMap<String, BTreeMap<String, Constraint>> = BTreeMap::new();
    for row in rows(db, catalog::constraints(backend)).await? {
        let table: String = row.try_get("", "table_name")?;
        if optional_tables.contains(&table) {
            continue;
        }
        let name: String = row.try_get("", "constraint_name")?;
        ensure!(
            row.try_get::<String>("", "compatible")? == "yes",
            "unenforced or altered constraint: {table}/{name}"
        );
        let item = constraints
            .entry(table)
            .or_default()
            .entry(name)
            .or_default();
        item.kind = row.try_get("", "kind")?;
        item.table = row.try_get("", "foreign_table")?;
        item.delete = row.try_get("", "delete_rule")?;
        item.update = row.try_get("", "update_rule")?;
        item.expression = row.try_get("", "expression")?;
        if backend == DatabaseBackend::Postgres {
            item.columns = serde_json::from_str(&row.try_get::<String>("", "columns_json")?)?;
            item.references = serde_json::from_str(&row.try_get::<String>("", "references_json")?)?;
        } else {
            if let Some(column) = row.try_get::<Option<String>>("", "column_name")? {
                item.columns.push(column);
            }
            if let Some(column) = row.try_get::<Option<String>>("", "foreign_column")? {
                item.references.push(column);
            }
        }
    }
    for table in &expected {
        let observed = columns
            .remove(&table.name)
            .context("missing table columns")?;
        ensure!(
            observed.len() == table.columns.len(),
            "column inventory differs: {}",
            table.name
        );
        for (column, row) in table.columns.iter().zip(&observed) {
            if backend == DatabaseBackend::MySql && table.name == "requests" && column.binary {
                ensure!(
                    row.try_get::<String>("", "binary_value")? == "yes",
                    "requests.{} requires utf8mb4_0900_bin; stop writers and correct the metering identity collations on a verified backup before restart",
                    column.name
                );
            }
            validate_column(backend, column, row)
                .with_context(|| format!("column {}.{}", table.name, column.name))?;
        }
        validate_constraints(
            backend,
            table,
            constraints.remove(&table.name).unwrap_or_default(),
        )?;
        validate_indexes(
            backend,
            table,
            indexes.remove(&table.name).unwrap_or_default(),
        )?;
    }
    ensure!(
        columns.is_empty() && indexes.is_empty() && constraints.is_empty(),
        "foreign catalog objects"
    );
    if backend == DatabaseBackend::Postgres {
        let mut automatic = expected
            .iter()
            .flat_map(|table| {
                table
                    .columns
                    .iter()
                    .filter(|column| column.automatic)
                    .map(|column| (table.name.clone(), column.name.clone()))
            })
            .collect::<BTreeSet<_>>();
        for row in rows(db, catalog::SEQUENCES).await? {
            let identity = (
                row.try_get::<String>("", "table_name")?,
                row.try_get::<String>("", "column_name")?,
            );
            ensure!(
                row.try_get::<String>("", "compatible")? == "yes",
                "invalid sequence definition"
            );
            ensure!(automatic.remove(&identity), "unowned or duplicate sequence");
        }
        ensure!(automatic.is_empty(), "missing automatic column sequence");
    }
    Ok(())
}

fn kind(backend: DatabaseBackend, column: &Column) -> String {
    if backend == DatabaseBackend::Postgres {
        return column.kind.replacen("varchar", "character varying", 1);
    }
    if let Some(kind) = &column.mysql_kind {
        return kind.clone();
    }
    match column.kind.as_str() {
        "integer" => "int".into(),
        "boolean" => "tinyint(1)".into(),
        "varchar" => "varchar(255)".into(),
        other => other.into(),
    }
}
fn validate_column(backend: DatabaseBackend, column: &Column, row: &QueryResult) -> Result<()> {
    ensure!(
        row.try_get::<String>("", "column_name")? == column.name,
        "column order/name differs"
    );
    ensure!(
        row.try_get::<String>("", "kind")? == kind(backend, column),
        "column type differs"
    );
    ensure!(
        (row.try_get::<String>("", "nullable")? == "yes") == column.nullable,
        "nullability differs"
    );
    ensure!(
        row.try_get::<String>("", "compatible")? == "yes",
        "generated, identity or foreign type"
    );
    if column.kind.starts_with("varchar") || column.kind == "text" {
        ensure!(
            row.try_get::<String>("", "collation_valid")? == "yes",
            "unsupported text comparison"
        );
        if column.binary {
            ensure!(
                row.try_get::<String>("", "binary_value")? == "yes",
                "identity collation is not byte-exact"
            );
        }
    }
    ensure!(
        (row.try_get::<String>("", "automatic")? == "yes") == column.automatic,
        "automatic column behavior differs"
    );
    let default: Option<String> = row.try_get("", "default_value")?;
    ensure!(
        default_matches(backend, column, default.as_deref()),
        "column default differs"
    );
    Ok(())
}
fn default_matches(backend: DatabaseBackend, column: &Column, actual: Option<&str>) -> bool {
    if column.automatic {
        return if backend == DatabaseBackend::Postgres {
            actual.is_some_and(|value| {
                value.starts_with("nextval('") && value.ends_with("'::regclass)")
            })
        } else {
            actual.is_none()
        };
    }
    match (&column.default, actual) {
        (None, None) => true,
        (Some(expected), Some(actual)) => {
            if backend == DatabaseBackend::MySql
                && let Some(literal) = expected
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
            {
                return actual == literal.replace("''", "'");
            }
            let actual = normalized(actual);
            let expected = normalized(expected);
            actual == expected
        }
        _ => false,
    }
}
fn validate_indexes(
    backend: DatabaseBackend,
    table: &Table,
    mut actual: BTreeMap<String, ObservedIndex>,
) -> Result<()> {
    for expected in &table.indexes {
        let observed = actual
            .remove(&expected.name)
            .with_context(|| format!("missing index {}", expected.name))?;
        let prefixes = expected
            .columns
            .iter()
            .map(|column| {
                if backend == DatabaseBackend::MySql {
                    expected.mysql_prefixes.get(column).copied().map(i64::from)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        ensure!(
            observed.columns == expected.columns
                && observed.prefixes == prefixes
                && observed.unique == expected.unique
                && !observed.primary,
            "index changed: {}",
            expected.name
        );
    }
    let mut primary = !table.primary.is_empty();
    let mut unique = table.unique.clone();
    for (name, observed) in actual {
        ensure!(
            observed.prefixes.iter().all(Option::is_none),
            "unexpected prefix on constraint or foreign-key index: {}/{}",
            table.name,
            name
        );
        if observed.primary && primary {
            ensure!(
                observed.unique && observed.columns == table.primary,
                "primary index differs: {}",
                table.name
            );
            primary = false;
        } else if observed.unique && !observed.primary {
            let position = unique
                .iter()
                .position(|columns| columns == &observed.columns)
                .context("unexpected unique index")?;
            unique.remove(position);
        } else {
            ensure!(
                backend == DatabaseBackend::MySql
                    && !observed.primary
                    && table
                        .foreign
                        .iter()
                        .any(|foreign| foreign.columns == observed.columns),
                "unexpected index: {}/{}",
                table.name,
                name
            );
        }
    }
    ensure!(
        !primary && unique.is_empty(),
        "missing primary/unique index: {}",
        table.name
    );
    Ok(())
}
fn validate_constraints(
    backend: DatabaseBackend,
    table: &Table,
    actual: BTreeMap<String, Constraint>,
) -> Result<()> {
    let mut primary = !table.primary.is_empty();
    let mut unique = table.unique.clone();
    if backend == DatabaseBackend::MySql {
        unique.extend(
            table
                .indexes
                .iter()
                .filter(|index| index.unique)
                .map(|index| index.columns.clone()),
        );
    }
    let mut foreign = table.foreign.clone();
    let mut checks = table
        .checks
        .iter()
        .map(|expression| normalized(expression))
        .collect::<Vec<_>>();
    for (_, constraint) in actual {
        match constraint.kind.as_str() {
            "p" if primary => {
                ensure!(
                    constraint.columns == table.primary,
                    "primary key differs: {}",
                    table.name
                );
                primary = false;
            }
            "u" => {
                let position = unique
                    .iter()
                    .position(|columns| columns == &constraint.columns)
                    .context("unexpected unique constraint")?;
                unique.remove(position);
            }
            "f" => {
                let observed = Foreign {
                    columns: constraint.columns,
                    table: constraint.table,
                    references: constraint.references,
                    delete: rule(backend, &constraint.delete),
                    update: rule(backend, &constraint.update),
                };
                let position = foreign
                    .iter()
                    .position(|expected| {
                        expected.columns == observed.columns
                            && expected.table == observed.table
                            && expected.references == observed.references
                            && rule(backend, &expected.delete) == observed.delete
                            && rule(backend, &expected.update) == observed.update
                    })
                    .context("foreign key differs")?;
                foreign.remove(position);
            }
            "c" => {
                let expression = normalized(&constraint.expression);
                let position = checks
                    .iter()
                    .position(|expected| check_matches(backend, expected, &expression))
                    .with_context(|| format!("check constraint differs: {}", table.name))?;
                checks.remove(position);
            }
            _ => anyhow::bail!("unexpected constraint: {}", table.name),
        }
    }
    ensure!(
        !primary && unique.is_empty() && foreign.is_empty() && checks.is_empty(),
        "missing current constraints: {}",
        table.name
    );
    Ok(())
}
fn check_matches(backend: DatabaseBackend, expected: &str, observed: &str) -> bool {
    // MySQL 8.4 can serialize quotes in CHECK_CLAUSE as backslash-quote.
    // Compare the escaped spelling of the trusted pattern without decoding
    // escapes in an arbitrary catalog expression.
    if backend == DatabaseBackend::Postgres
        && let Some((column, bounds)) = expected.split_once("between")
        && column
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && let Some((lower, upper)) = bounds.split_once("and")
        && lower.parse::<i64>().is_ok()
        && upper.parse::<i64>().is_ok()
        && observed == format!("{column}>={lower}and{column}<={upper}")
    {
        return true;
    }
    expected == observed
        // PostgreSQL deparses this integer IN constraint as a scalar-array
        // comparison. Recognize only the exact compiled domain and column;
        // arbitrary ANY/ALL expressions must still fail the catalog check.
        || (backend == DatabaseBackend::Postgres
            && expected == "continuation_epoch_requiredin0,1"
            && observed == "continuation_epoch_required=anyarray[0,1]")
        || (backend == DatabaseBackend::MySql && expected.replace('\'', "\\'") == observed)
}
fn rule(backend: DatabaseBackend, value: &str) -> String {
    if backend == DatabaseBackend::MySql && value == "NO ACTION" {
        "RESTRICT".into()
    } else {
        value.into()
    }
}
fn normalized(value: &str) -> String {
    let casts = [
        "::character varying[]",
        "::character varying",
        "::text[]",
        "::text",
        "::integer",
        "::bigint",
    ];
    let mut literal = false;
    let mut out = String::new();
    let mut offset = 0;
    while offset < value.len() {
        let remaining = &value[offset..];
        if !literal {
            if let Some(cast) = casts.iter().find(|cast| remaining.starts_with(**cast)) {
                offset += cast.len();
                continue;
            }
            if remaining.starts_with("_utf8mb4'") || remaining.starts_with("_utf8mb4\\'") {
                offset += "_utf8mb4".len();
                continue;
            }
        }
        let Some(character) = remaining.chars().next() else {
            break;
        };
        offset += character.len_utf8();
        if character == '\'' {
            literal = !literal;
            out.push(character);
        } else if literal {
            out.push(character);
        } else if !character.is_ascii_whitespace()
            && !matches!(character, '(' | ')' | '"')
            && character != char::from(96)
        {
            out.push(character.to_ascii_lowercase());
        }
    }
    if (out.starts_with("publication_state=anyarray[")
        || out.starts_with("storage_kind=anyarray[")
        || out.starts_with("escalated=anyarray[")
        || out.starts_with("protocol=anyarray[")
        || out.starts_with("state=anyarray["))
        && out.ends_with(']')
    {
        out = out.replacen("=anyarray[", "in", 1);
        out.pop();
    }
    out
}
