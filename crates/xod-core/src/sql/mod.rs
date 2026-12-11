pub mod ast;
pub mod datetime;
pub mod eval;
pub mod functions;
pub mod lexer;
pub mod parser;
pub mod types;

use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use thiserror::Error;

use crate::database::Database;
use crate::sql::types::{DatabaseSqlSchema, SqlType, SqlValue};

/// Stable SQL error with PLAN-045 section 9 error code (`XQ001`..`XQ014`).
#[derive(Debug, Clone, Error)]
#[error("{code}: {message}")]
pub struct SqlError {
    pub code: &'static str,
    pub message: String,
    pub line: usize,
    pub col: usize,
}

impl SqlError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            line: 0,
            col: 0,
        }
    }

    pub fn syntax(message: impl Into<String>, line: usize, col: usize) -> Self {
        Self {
            code: "XQ001",
            message: message.into(),
            line,
            col,
        }
    }

    pub fn unknown_table(name: &str) -> Self {
        Self::new("XQ002", format!("no table named '{name}'"))
    }

    pub fn ambiguous(msg: impl Into<String>) -> Self {
        Self::new("XQ003", msg)
    }

    pub fn unknown_column(name: &str) -> Self {
        Self::new("XQ004", format!("no column or path '{name}'"))
    }

    pub fn type_err(msg: impl Into<String>) -> Self {
        Self::new("XQ005", msg)
    }

    pub fn aggregate_err(msg: impl Into<String>) -> Self {
        Self::new("XQ006", msg)
    }

    pub fn overflow(msg: impl Into<String>) -> Self {
        Self::new("XQ007", msg)
    }

    pub fn div_zero() -> Self {
        Self::new("XQ010", "division by zero")
    }

    pub fn cardinality(msg: impl Into<String>) -> Self {
        Self::new("XQ011", msg)
    }
}

/// Non-fatal SQL warning (e.g. `XQ008` locked encrypted column).
#[derive(Debug, Clone, Serialize)]
pub struct SqlWarning {
    pub code: &'static str,
    pub message: String,
}

/// Result column metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub sql_type: SqlType,
}

/// Result of executing a XOD SQL `SELECT` query.
#[derive(Debug, Clone)]
pub struct SqlResult {
    pub columns: Vec<SqlColumn>,
    pub rows: Vec<Vec<SqlValue>>,
    pub warnings: Vec<SqlWarning>,
}

impl SqlResult {
    pub fn to_json(&self) -> JsonValue {
        let rows: Vec<JsonValue> = self
            .rows
            .iter()
            .map(|r| JsonValue::Array(r.iter().map(SqlValue::to_json).collect()))
            .collect();
        json!({
            "columns": self.columns,
            "rows": rows,
            "warnings": self.warnings,
        })
    }
}

/// Executes a XOD SQL `SELECT` query against an opened [`Database`].
///
/// When `schema` is `None`, column types are read from each table's embedded
/// `<Schema>` manifest (or inferred as `TEXT` when no manifest is present).
pub fn execute_sql(
    db: &Database,
    sql: &str,
    schema: Option<&DatabaseSqlSchema>,
) -> Result<SqlResult, SqlError> {
    let query = parser::parse_query(sql)?;
    eval::execute_query(db, &query, schema)
}
