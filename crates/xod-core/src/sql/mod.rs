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
    /// Optional clock for `CURRENT_DATE` and `CURRENT_TIMESTAMP` (defaults to current UTC time).
    pub now_utc: Option<SqlTimestampTz>,
}

/// Converts milliseconds since Unix epoch (`1970-01-01T00:00:00Z`) into a UTC `SqlTimestampTz`.
#[cfg(any(target_arch = "wasm32", test))]
fn utc_from_unix_millis(ms: f64) -> SqlTimestampTz {
    const DAYS_TO_1970: i64 = 719_162;
    const TICKS_PER_MILLISECOND: i64 = 10_000;
    let ms_i64 = if ms.is_finite() { ms.trunc() as i64 } else { 0 };
    let ticks = DAYS_TO_1970 * TICKS_PER_DAY + ms_i64.saturating_mul(TICKS_PER_MILLISECOND);
    SqlTimestampTz {
        utc_ticks: ticks,
        offset_minutes: 0,
    }
}

/// Returns the current UTC timestamp (using `SystemTime` on native targets and `js_sys::Date::now()`
/// on `wasm32`, unless overridden via `QueryOptions::now_utc`).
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
        utc_from_unix_millis(js_sys::Date::now())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::OpenOptions;
    use crate::storage::{MemoryStorage, WritableStorage};

    fn sample_map_db() -> Database {
        let mut mem = MemoryStorage::new();
        mem.write_file(
            "app.xod",
            br#"<Database Format="xml" Version="2.2"></Database>"#,
        )
        .unwrap();
        mem.write_file(
            "App.Item.xtab",
            br#"<Table>
                <Schema>
                    <Column name="Id" type="int64" key="true" />
                    <Column name="Order" type="text" />
                    <Column name="Meta" type="map" />
                </Schema>
                <Pages><Page file="p00010001.xpag" count="1" /></Pages>
            </Table>"#,
        )
        .unwrap();
        mem.write_file(
            "p00010001.xpag",
            br#"<TablePage><Rows>
                <Row code="r1">
                    <Item>
                        <Id>1</Id>
                        <Order>first</Order>
                        <Meta collType="dictionary">
                            <Entry key="color">blue</Entry>
                        </Meta>
                    </Item>
                </Row>
            </Rows></TablePage>"#,
        )
        .unwrap();
        Database::open(&mem, OpenOptions::default()).unwrap()
    }

    #[test]
    fn parameter_subscripts_work_with_positional_named_and_aliases() {
        let db = sample_map_db();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), Some("alpha".to_string()));
        map.insert("key".to_string(), Some("blue".to_string()));
        map.insert("empty".to_string(), None);

        // Positional parameter subscript with explicit alias + bracketed identifiers + map column subscript
        let opts = QueryOptions {
            params: SqlParams::new()
                .with_positional(SqlValue::Map(map.clone()))
                .with_named("m", SqlValue::Map(map.clone())),
            ..Default::default()
        };
        let res = execute_sql_with_options(
            &db,
            "SELECT ?['a'] AS alias, @m['key'] AS [Named Key], [Order], Meta['color'] AS col_val FROM [Item] WHERE Meta['color'] = @m['key']",
            opts,
        )
        .unwrap();

        assert_eq!(res.columns.len(), 4);
        assert_eq!(res.columns[0].name, "alias");
        assert_eq!(res.columns[1].name, "Named Key");
        assert_eq!(res.columns[2].name, "Order");
        assert_eq!(res.columns[3].name, "col_val");
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0].to_json(), json!("alpha"));
        assert_eq!(res.rows[0][1].to_json(), json!("blue"));
        assert_eq!(res.rows[0][2].to_json(), json!("first"));
        assert_eq!(res.rows[0][3].to_json(), json!("blue"));

        // Positional map subscripted by positional key parameter, plus missing/null key lookup
        let opts2 = QueryOptions {
            params: SqlParams::new()
                .with_positional(SqlValue::Map(map.clone()))
                .with_positional(SqlValue::Text("a".to_string()))
                .with_named("m", SqlValue::Map(map)),
            ..Default::default()
        };
        let res2 = execute_sql_with_options(
            &db,
            "SELECT ?[?] AS dyn_val, @m['missing'] AS miss, @m['empty'] AS nil_val FROM Item",
            opts2,
        )
        .unwrap();
        assert_eq!(res2.rows[0][0].to_json(), json!("alpha"));
        assert!(res2.rows[0][1].is_null());
        assert!(res2.rows[0][2].is_null());

        // Non-map parameter subscript produces XQ005 type error
        let bad_opts = QueryOptions {
            params: SqlParams::new().with_positional(SqlValue::Integer(42)),
            ..Default::default()
        };
        let err = execute_sql_with_options(&db, "SELECT ?['a'] FROM Item", bad_opts).unwrap_err();
        assert_eq!(err.code, "XQ005");
    }

    #[test]
    fn utc_from_unix_millis_converts_epoch_and_timestamps_accurately() {
        let epoch = utc_from_unix_millis(0.0);
        assert_eq!(epoch.to_string(), "1970-01-01T00:00:00.0000000+00:00");

        // 2023-11-14T22:13:20.500Z = 1_700_000_000_500 ms
        let ts = utc_from_unix_millis(1_700_000_000_500.0);
        assert_eq!(ts.to_string(), "2023-11-14T22:13:20.5000000+00:00");

        // Non-finite fallback returns Unix epoch cleanly
        let nan_ts = utc_from_unix_millis(f64::NAN);
        assert_eq!(nan_ts.to_string(), "1970-01-01T00:00:00.0000000+00:00");
    }
}
