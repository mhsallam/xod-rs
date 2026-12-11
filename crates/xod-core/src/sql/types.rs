use std::cmp::Ordering;
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use crate::index::ordinal_cmp;
use crate::sql::datetime::{SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz};

/// SQL column/expression type (PLAN-045 section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SqlType {
    Null,
    Boolean,
    Integer,
    Double,
    Decimal,
    Text,
    Uuid,
    Timestamp,
    Timestamptz,
    Date,
    Time,
    Interval,
    Array,
    Map,
}

impl SqlType {
    pub fn name(self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Boolean => "BOOLEAN",
            Self::Integer => "INTEGER",
            Self::Double => "DOUBLE",
            Self::Decimal => "DECIMAL",
            Self::Text => "TEXT",
            Self::Uuid => "UUID",
            Self::Timestamp => "TIMESTAMP",
            Self::Timestamptz => "TIMESTAMPTZ",
            Self::Date => "DATE",
            Self::Time => "TIME",
            Self::Interval => "INTERVAL",
            Self::Array => "ARRAY",
            Self::Map => "MAP",
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Integer | Self::Double | Self::Decimal)
    }

    pub fn from_type_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "BOOL" | "BOOLEAN" => Some(Self::Boolean),
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" => Some(Self::Integer),
            "DOUBLE" | "FLOAT" | "REAL" => Some(Self::Double),
            "DECIMAL" | "NUMERIC" => Some(Self::Decimal),
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" => Some(Self::Text),
            "UUID" | "GUID" => Some(Self::Uuid),
            "TIMESTAMP" | "DATETIME" => Some(Self::Timestamp),
            "TIMESTAMPTZ" | "DATETIMEOFFSET" => Some(Self::Timestamptz),
            "DATE" => Some(Self::Date),
            "TIME" => Some(Self::Time),
            "INTERVAL" | "TIMESPAN" => Some(Self::Interval),
            _ => None,
        }
    }
}

/// Column storage metadata for SQL execution (either from `<Schema>` manifest or provided externally).
#[derive(Debug, Clone)]
pub struct SqlColumnSchema {
    pub name: String,
    pub sql_type: SqlType,
    /// True if the underlying C# type is `float` (`float32`), so values parse as `f32` then widen to `f64` (G2).
    pub is_float32: bool,
    /// Optional crypto method name (`"sha256"`, `"aes256"`, etc.).
    pub crypto: Option<String>,
}

/// Table schema for SQL execution.
#[derive(Debug, Clone, Default)]
pub struct TableSqlSchema {
    pub columns: Vec<SqlColumnSchema>,
}

impl TableSqlSchema {
    pub fn find_column(&self, name: &str) -> Option<&SqlColumnSchema> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }
}

/// Database-wide SQL schema (`full_table_name -> TableSqlSchema`).
pub type DatabaseSqlSchema = BTreeMap<String, TableSqlSchema>;

/// Runtime value of a SQL expression.
#[derive(Debug, Clone)]
pub enum SqlValue {
    Null,
    Bool(bool),
    Integer(i64),
    Double(f64),
    Decimal(Decimal),
    Text(String),
    Uuid(String),
    Timestamp(SqlTimestamp),
    Timestamptz(SqlTimestampTz),
    Date(SqlDate),
    Time(SqlTime),
    Interval(SqlInterval),
    Array(Vec<Option<String>>),
    Map(BTreeMap<String, Option<String>>),
}

/// Maximum exact integer in IEEE-754 double / JSON (`2^53 - 1`).
const MAX_SAFE_JSON_INT: i64 = 9_007_199_254_740_991;

impl SqlValue {
    pub fn sql_type(&self) -> SqlType {
        match self {
            Self::Null => SqlType::Null,
            Self::Bool(_) => SqlType::Boolean,
            Self::Integer(_) => SqlType::Integer,
            Self::Double(_) => SqlType::Double,
            Self::Decimal(_) => SqlType::Decimal,
            Self::Text(_) => SqlType::Text,
            Self::Uuid(_) => SqlType::Uuid,
            Self::Timestamp(_) => SqlType::Timestamp,
            Self::Timestamptz(_) => SqlType::Timestamptz,
            Self::Date(_) => SqlType::Date,
            Self::Time(_) => SqlType::Time,
            Self::Interval(_) => SqlType::Interval,
            Self::Array(_) => SqlType::Array,
            Self::Map(_) => SqlType::Map,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Parses a stored invariant scalar string into a typed `SqlValue`.
    pub fn parse_stored(raw: &str, col_type: SqlType, is_float32: bool) -> Option<Self> {
        match col_type {
            SqlType::Null => Some(Self::Null),
            SqlType::Boolean => match raw.to_ascii_lowercase().as_str() {
                "true" => Some(Self::Bool(true)),
                "false" => Some(Self::Bool(false)),
                _ => None,
            },
            SqlType::Integer => raw.trim().parse::<i64>().ok().map(Self::Integer),
            SqlType::Double => {
                if is_float32 {
                    let f = raw.trim().parse::<f32>().ok()?;
                    Some(Self::Double(f as f64))
                } else {
                    raw.trim().parse::<f64>().ok().map(Self::Double)
                }
            }
            SqlType::Decimal => raw.trim().parse::<Decimal>().ok().map(Self::Decimal),
            SqlType::Text => Some(Self::Text(raw.to_string())),
            SqlType::Uuid => Some(Self::Uuid(raw.trim().to_ascii_lowercase())),
            SqlType::Timestamp => SqlTimestamp::parse(raw).map(Self::Timestamp),
            SqlType::Timestamptz => SqlTimestampTz::parse(raw).map(Self::Timestamptz),
            SqlType::Date => SqlDate::parse(raw).map(Self::Date),
            SqlType::Time => SqlTime::parse(raw).map(Self::Time),
            SqlType::Interval => SqlInterval::parse(raw).map(Self::Interval),
            SqlType::Array | SqlType::Map => None,
        }
    }

    /// Converts to the JSON wire form used by `conformance/cases/*.json` and `xod-cli`/`xod-wasm`.
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Null => JsonValue::Null,
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::Integer(i) => {
                if i.unsigned_abs() <= MAX_SAFE_JSON_INT as u64 {
                    JsonValue::Number((*i).into())
                } else {
                    JsonValue::String(i.to_string())
                }
            }
            Self::Double(d) => {
                if d.is_finite() {
                    if d.fract() == 0.0 && d.abs() < 1e15 {
                        JsonValue::Number((*d as i64).into())
                    } else {
                        JsonNumber::from_f64(*d)
                            .map(JsonValue::Number)
                            .unwrap_or(JsonValue::Null)
                    }
                } else {
                    JsonValue::String(d.to_string())
                }
            }
            Self::Decimal(d) => JsonValue::String(d.to_string()),
            Self::Text(s) => JsonValue::String(s.clone()),
            Self::Uuid(u) => JsonValue::String(u.clone()),
            Self::Timestamp(t) => JsonValue::String(t.to_string()),
            Self::Timestamptz(t) => JsonValue::String(t.to_string()),
            Self::Date(d) => JsonValue::String(d.to_string()),
            Self::Time(t) => JsonValue::String(t.to_string()),
            Self::Interval(i) => JsonValue::String(i.to_string()),
            Self::Array(items) => JsonValue::Array(
                items
                    .iter()
                    .map(|o| match o {
                        Some(s) => JsonValue::String(s.clone()),
                        None => JsonValue::Null,
                    })
                    .collect(),
            ),
            Self::Map(entries) => {
                let mut m = JsonMap::new();
                for (k, v) in entries {
                    m.insert(
                        k.clone(),
                        match v {
                            Some(s) => JsonValue::String(s.clone()),
                            None => JsonValue::Null,
                        },
                    );
                }
                JsonValue::Object(m)
            }
        }
    }
}

/// Compares two non-null SQL values, coercing numeric/date/uuid pairs per PLAN-045.
/// Returns `None` if either is `Null` or types are incomparable.
pub fn compare_values(a: &SqlValue, b: &SqlValue) -> Option<Ordering> {
    match (a, b) {
        (SqlValue::Null, _) | (_, SqlValue::Null) => None,
        (SqlValue::Bool(x), SqlValue::Bool(y)) => Some(x.cmp(y)),
        (SqlValue::Integer(x), SqlValue::Integer(y)) => Some(x.cmp(y)),
        (SqlValue::Integer(x), SqlValue::Decimal(y)) => Some(Decimal::from(*x).cmp(y)),
        (SqlValue::Decimal(x), SqlValue::Integer(y)) => Some(x.cmp(&Decimal::from(*y))),
        (SqlValue::Decimal(x), SqlValue::Decimal(y)) => Some(x.cmp(y)),
        (SqlValue::Double(x), SqlValue::Double(y)) => x.partial_cmp(y),
        (SqlValue::Integer(x), SqlValue::Double(y)) => (*x as f64).partial_cmp(y),
        (SqlValue::Double(x), SqlValue::Integer(y)) => x.partial_cmp(&(*y as f64)),
        (SqlValue::Decimal(x), SqlValue::Double(y)) => {
            use rust_decimal::prelude::ToPrimitive;
            x.to_f64()?.partial_cmp(y)
        }
        (SqlValue::Double(x), SqlValue::Decimal(y)) => {
            use rust_decimal::prelude::ToPrimitive;
            x.partial_cmp(&y.to_f64()?)
        }
        (SqlValue::Text(x), SqlValue::Text(y)) => Some(ordinal_cmp(x, y)),
        (SqlValue::Uuid(x), SqlValue::Uuid(y)) => Some(x.cmp(y)),
        (SqlValue::Uuid(x), SqlValue::Text(y)) => Some(x.cmp(&y.to_ascii_lowercase())),
        (SqlValue::Text(x), SqlValue::Uuid(y)) => Some(x.to_ascii_lowercase().cmp(y)),
        (SqlValue::Timestamp(x), SqlValue::Timestamp(y)) => Some(x.cmp(y)),
        (SqlValue::Timestamp(x), SqlValue::Date(y)) => Some(x.cmp(&y.to_timestamp())),
        (SqlValue::Date(x), SqlValue::Timestamp(y)) => Some(x.to_timestamp().cmp(y)),
        (SqlValue::Timestamptz(x), SqlValue::Timestamptz(y)) => Some(x.cmp(y)),
        (SqlValue::Date(x), SqlValue::Date(y)) => Some(x.cmp(y)),
        (SqlValue::Time(x), SqlValue::Time(y)) => Some(x.cmp(y)),
        (SqlValue::Interval(x), SqlValue::Interval(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Checks if two SQL types can be compared.
pub fn types_comparable(a: SqlType, b: SqlType) -> bool {
    if a == SqlType::Null || b == SqlType::Null || a == b {
        return true;
    }
    if a.is_numeric() && b.is_numeric() {
        return true;
    }
    matches!(
        (a, b),
        (SqlType::Uuid, SqlType::Text)
            | (SqlType::Text, SqlType::Uuid)
            | (SqlType::Date, SqlType::Timestamp)
            | (SqlType::Timestamp, SqlType::Date)
    )
}

/// Canonical key for grouping / DISTINCT equality (NULL equals NULL in GROUP BY / DISTINCT).
pub fn group_key(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => "N".to_string(),
        SqlValue::Bool(b) => format!("B:{b}"),
        SqlValue::Integer(i) => format!("I:{i}"),
        SqlValue::Decimal(d) => format!("M:{}", d.normalize()),
        SqlValue::Double(d) => {
            let bits = if *d == 0.0 { 0.0f64.to_bits() } else { d.to_bits() };
            format!("F:{bits:016x}")
        }
        SqlValue::Text(s) => format!("S:{s}"),
        SqlValue::Uuid(u) => format!("U:{u}"),
        SqlValue::Timestamp(t) => format!("T:{}", t.ticks),
        SqlValue::Timestamptz(t) => format!("Z:{}", t.utc_ticks),
        SqlValue::Date(d) => format!("D:{}", d.0),
        SqlValue::Time(t) => format!("K:{}", t.0),
        SqlValue::Interval(i) => format!("V:{}", i.0),
        SqlValue::Array(_) | SqlValue::Map(_) => format!("J:{}", v.to_json()),
    }
}
