use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{
    Connection, OpenFlags, params_from_iter,
    types::{Value as SqlValue, ValueRef},
};
use serde_json::{Map, Value};

pub type Row = Map<String, Value>;

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub decl_type: String,
    pub pk: i64,
}

impl Column {
    pub fn is_text(&self) -> bool {
        matches!(self.decl_type.to_ascii_uppercase().as_str(), "TEXT" | "")
    }
}

/// Open a database strictly read-only and pin one read snapshot for the whole connection.
pub fn open_snapshot(path: &Path) -> Result<Connection> {
    if !path.is_file() {
        bail!("{} does not exist", path.display());
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("failed to open {} read-only", path.display()))?;
    conn.execute_batch("BEGIN DEFERRED")?;
    Ok(conn)
}

pub fn user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

pub fn tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

pub fn has_table(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |_| Ok(()),
        )
        .is_ok())
}

pub fn columns(conn: &Connection, table: &str) -> Result<Vec<Column>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
    let columns = stmt
        .query_map([], |row| {
            Ok(Column {
                name: row.get(1)?,
                decl_type: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                pk: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(columns)
}

pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// Rows of `table` whose `column` is one of `values`, in chunks to stay under SQLite's
/// variable limit. Returns nothing when the table or column does not exist.
pub fn fetch_in<I, S>(conn: &Connection, table: &str, column: &str, values: I) -> Result<Vec<Row>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let values = values
        .into_iter()
        .map(|value| value.as_ref().to_owned())
        .collect::<Vec<_>>();
    if values.is_empty() || !has_table(conn, table)? {
        return Ok(Vec::new());
    }
    let cols = columns(conn, table)?;
    if !cols.iter().any(|col| col.name == column) {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for chunk in values.chunks(500) {
        let sql = format!(
            "SELECT * FROM {} WHERE {} IN ({})",
            quote(table),
            quote(column),
            placeholders(chunk.len())
        );
        rows.extend(query_rows(conn, &sql, chunk.iter())?);
    }
    Ok(rows)
}

pub fn query_rows<P>(conn: &Connection, sql: &str, params: P) -> Result<Vec<Row>>
where
    P: IntoIterator,
    P::Item: rusqlite::ToSql,
{
    let mut stmt = conn.prepare(sql)?;
    let names = stmt
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut map = Map::new();
        for (index, name) in names.iter().enumerate() {
            map.insert(name.clone(), to_json(row.get_ref(index)?));
        }
        out.push(map);
    }
    Ok(out)
}

pub fn to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => Value::from(number),
        ValueRef::Real(number) => serde_json::Number::from_f64(number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(bytes) => {
            let mut map = Map::new();
            map.insert("$blob".to_owned(), Value::String(STANDARD.encode(bytes)));
            Value::Object(map)
        }
    }
}

pub fn to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .map(SqlValue::Integer)
            .or_else(|| number.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        Value::String(text) => SqlValue::Text(text.clone()),
        Value::Object(map) => match map.get("$blob").and_then(Value::as_str) {
            Some(encoded) if map.len() == 1 => STANDARD
                .decode(encoded)
                .map(SqlValue::Blob)
                .unwrap_or_else(|_| SqlValue::Text(value.to_string())),
            _ => SqlValue::Text(value.to_string()),
        },
        Value::Array(_) => SqlValue::Text(value.to_string()),
    }
}

pub fn insert(conn: &Connection, table: &str, row: &Row) -> rusqlite::Result<usize> {
    let names = row.keys().map(|key| quote(key)).collect::<Vec<_>>();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote(table),
        names.join(","),
        placeholders(names.len())
    );
    conn.execute(&sql, params_from_iter(row.values().map(to_sql)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_sqlite_values() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (a TEXT, b INTEGER, c REAL, d BLOB, e TEXT)")
            .unwrap();
        let mut row = Row::new();
        row.insert("a".into(), Value::from("x"));
        row.insert("b".into(), Value::from(7));
        row.insert("c".into(), Value::from(1.5));
        row.insert(
            "d".into(),
            serde_json::json!({ "$blob": STANDARD.encode([1u8, 2, 3]) }),
        );
        row.insert("e".into(), Value::Null);
        insert(&conn, "t", &row).unwrap();
        let rows = query_rows(&conn, "SELECT * FROM t", std::iter::empty::<&str>()).unwrap();
        assert_eq!(rows, vec![row]);
        assert!(fetch_in(&conn, "missing", "a", ["x"]).unwrap().is_empty());
        assert_eq!(fetch_in(&conn, "t", "a", ["x"]).unwrap().len(), 1);
    }
}
