//! Backend DDL rendering for the compiled current schema declaration.
use super::*;

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn names(columns: &[String]) -> String {
    columns
        .iter()
        .map(|name| identifier(name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn column(backend: DatabaseBackend, value: &Column) -> Result<String> {
    let kind = match backend {
        DatabaseBackend::Sqlite => value.sqlite_kind.as_ref().unwrap_or(&value.kind).clone(),
        DatabaseBackend::Postgres if value.automatic => {
            ensure!(matches!(value.kind.as_str(), "integer" | "bigint"));
            if value.kind == "bigint" {
                "bigserial"
            } else {
                "serial"
            }
            .into()
        }
        _ => super::kind(backend, value),
    };
    let mut sql = format!("{} {kind}", identifier(&value.name));
    if value.binary {
        sql.push_str(match backend {
            DatabaseBackend::Postgres => " COLLATE \"C\"",
            _ => " COLLATE BINARY",
        });
    }
    if !value.nullable {
        sql.push_str(" NOT NULL");
    }
    if value.automatic {
        match backend {
            DatabaseBackend::Postgres => {}
            _ => {
                ensure!(kind == "integer", "SQLite automatic key requires integer");
                sql.push_str(" PRIMARY KEY AUTOINCREMENT");
            }
        }
    }
    if let Some(default) = &value.default {
        sql.push_str(" DEFAULT ");
        sql.push_str(default);
    }
    Ok(sql)
}

fn table(backend: DatabaseBackend, value: &Table) -> Result<String> {
    let mut parts = value
        .columns
        .iter()
        .map(|c| column(backend, c))
        .collect::<Result<Vec<_>>>()?;
    let automatic = value.columns.iter().find(|column| column.automatic);
    if backend == DatabaseBackend::Sqlite
        && let Some(column) = automatic
    {
        ensure!(
            value.primary == [column.name.clone()],
            "automatic key must be the sole primary key"
        );
    } else if !value.primary.is_empty() {
        parts.push(format!("PRIMARY KEY ({})", names(&value.primary)));
    }
    for columns in &value.unique {
        parts.push(format!("UNIQUE ({})", names(columns)));
    }
    for foreign in &value.foreign {
        parts.push(format!(
            "FOREIGN KEY ({}) REFERENCES {} ({}) ON DELETE {} ON UPDATE {}",
            names(&foreign.columns),
            identifier(&foreign.table),
            names(&foreign.references),
            foreign.delete,
            foreign.update,
        ));
    }
    for check in &value.checks {
        parts.push(format!("CHECK {check}"));
    }
    let sql = format!(
        "CREATE TABLE {} ({})",
        identifier(&value.name),
        parts.join(", ")
    );

    Ok(sql)
}

fn index(table: &Table, value: &Index) -> String {
    let columns = value
        .columns
        .iter()
        .map(|name| identifier(name))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {}INDEX {} ON {} ({columns})",
        if value.unique { "UNIQUE " } else { "" },
        identifier(&value.name),
        identifier(&table.name)
    )
}

/// Render one table and its indexes for a later upgrade.
pub(super) fn table_statements(backend: DatabaseBackend, value: &Table) -> Result<Vec<String>> {
    let mut result = vec![table(backend, value)?];
    result.extend(value.indexes.iter().map(|item| index(value, item)));
    Ok(result)
}

pub(super) fn statements(backend: DatabaseBackend, mut tables: Vec<Table>) -> Result<Vec<String>> {
    let mut installed = BTreeSet::new();
    let mut result = Vec::new();
    while !tables.is_empty() {
        let at = tables
            .iter()
            .position(|table| {
                table
                    .foreign
                    .iter()
                    .all(|foreign| installed.contains(&foreign.table))
            })
            .context("cyclic or missing current schema dependency")?;
        let value = tables.remove(at);
        ensure!(
            installed.insert(value.name.clone()),
            "duplicate current table"
        );
        result.push(table(backend, &value)?);
        result.extend(
            value
                .indexes
                .iter()
                .map(|value_index| index(&value, value_index)),
        );
    }
    Ok(result)
}
