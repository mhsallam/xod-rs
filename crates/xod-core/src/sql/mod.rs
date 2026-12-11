pub mod ast;
pub mod datetime;
pub mod eval;
pub mod functions;
pub mod lexer;
pub mod parser;
pub mod types;

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use thiserror::Error;

use crate::database::Database;
use crate::sql::datetime::{SqlTimestampTz, TICKS_PER_DAY};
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

    pub fn param_err(msg: impl Into<String>) -> Self {
        Self::new("XQ012", msg)
    }
}

/// Bound SQL query parameters (`@name` and positional `?`).
#[derive(Debug, Default, Clone)]
pub struct SqlParams {
    pub named: BTreeMap<String, SqlValue>,
    pub positional: Vec<SqlValue>,
}

impl SqlParams {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_named(mut self, name: impl Into<String>, value: SqlValue) -> Self {
        self.named.insert(name.into(), value);
        self
    }

    pub fn with_positional(mut self, value: SqlValue) -> Self {
        self.positional.push(value);
        self
    }

    /// Parses parameters from a JSON object (`{ "id": 5 }`) or array (`[5, "kitchen"]`).
    pub fn from_json(v: &JsonValue) -> Result<Self, SqlError> {
        let mut p = Self::new();
        match v {
            JsonValue::Null => {}
            JsonValue::Object(map) => {
                for (k, val) in map {
                    p.named.insert(k.clone(), json_to_sql_value(val)?);
                }
            }
            JsonValue::Array(arr) => {
                for val in arr {
                    p.positional.push(json_to_sql_value(val)?);
                }
            }
            _ => {
                return Err(SqlError::param_err(
                    "parameters JSON must be an object or array",
                ));
            }
        }
        Ok(p)
    }
}

fn json_to_sql_value(v: &JsonValue) -> Result<SqlValue, SqlError> {
    match v {
        JsonValue::Null => Ok(SqlValue::Null),
        JsonValue::Bool(b) => Ok(SqlValue::Bool(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(SqlValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(SqlValue::Double(f))
            } else {
                Err(SqlError::param_err("unsupported numeric parameter"))
            }
        }
        JsonValue::String(s) => Ok(SqlValue::Text(s.clone())),
        _ => Err(SqlError::param_err(
            "SQL parameters must be scalar JSON values",
        )),
    }
}

/// Options for executing a SQL query (schema override, bound parameters, and clock).
#[derive(Debug, Default, Clone)]
pub struct QueryOptions<'a> {
    pub schema: Option<&'a DatabaseSqlSchema>,
    pub params: SqlParams,
    /// Optional clock for `CURRENT_DATE` and `CURRENT_TIMESTAMP` (defaults to current UTC time on native).
    pub now_utc: Option<SqlTimestampTz>,
}

/// Returns the current UTC timestamp (using `SystemTime` on native targets, Unix epoch on wasm32
/// unless overridden via `QueryOptions::now_utc`).
pub fn default_now_utc() -> SqlTimestampTz {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use crate::sql::datetime::TICKS_PER_SECOND;
        const DAYS_TO_1970: i64 = 719_162;
        let dur = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let ticks = DAYS_TO_1970 * TICKS_PER_DAY
            + (dur.as_secs() as i64) * TICKS_PER_SECOND
            + (dur.subsec_nanos() as i64) / 100;
        SqlTimestampTz {
            utc_ticks: ticks,
            offset_minutes: 0,
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        const DAYS_TO_1970: i64 = 719_162;
        SqlTimestampTz {
            utc_ticks: DAYS_TO_1970 * TICKS_PER_DAY,
            offset_minutes: 0,
        }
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

/// Result of executing a XOD SQL `SELECT` (or `EXPLAIN SELECT`) query.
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

/// Executes a XOD SQL `SELECT` (or `EXPLAIN SELECT`) query against an opened [`Database`].
pub fn execute_sql(
    db: &Database,
    sql: &str,
    schema: Option<&DatabaseSqlSchema>,
) -> Result<SqlResult, SqlError> {
    execute_sql_with_options(
        db,
        sql,
        QueryOptions {
            schema,
            ..QueryOptions::default()
        },
    )
}

/// Executes a XOD SQL query with explicit [`QueryOptions`] (bound parameters, schema, clock).
pub fn execute_sql_with_options(
    db: &Database,
    sql: &str,
    options: QueryOptions<'_>,
) -> Result<SqlResult, SqlError> {
    let query = parser::parse_query(sql)?;
    if options.params.positional.len() > query.positional_param_count {
        return Err(SqlError::param_err(format!(
            "got {} positional parameters, but query has only {} '?' placeholders",
            options.params.positional.len(),
            query.positional_param_count
        )));
    }
    eval::execute_query_with_options(db, &query, options)
}
