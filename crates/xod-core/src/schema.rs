use std::collections::BTreeMap;

use serde_json::Value;

use crate::dom::Element;

/// Column type as recorded in a `<Schema>` manifest (PLAN-046 section 10)
/// or in `conformance/format/column-types.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnType {
    Int,
    Decimal,
    Double,
    Float,
    Bool,
    Char,
    Text,
    Uuid,
    Enum(BTreeMap<String, i64>),
    Other(String),
}

/// Column type map for a single table (`column_name -> ColumnType`).
pub type TableColumnTypes = BTreeMap<String, ColumnType>;

/// Column type map for a database (`table_name -> TableColumnTypes`).
pub type DatabaseColumnTypes = BTreeMap<String, TableColumnTypes>;

impl ColumnType {
    pub fn from_manifest_column(col: &Element) -> Option<(String, Self)> {
        let name = col.attr("name")?.to_string();
        let raw_type = col.attr("type")?;
        let parsed = match raw_type {
            "int8" | "uint8" | "int16" | "uint16" | "int32" | "uint32" | "int64" | "uint64"
            | "int" => Self::Int,
            "decimal" => Self::Decimal,
            "float64" | "double" => Self::Double,
            "float32" | "float" => Self::Float,
            "bool" => Self::Bool,
            "char" => Self::Char,
            "text" => Self::Text,
            "uuid" => Self::Uuid,
            "enum" => {
                let mut members = BTreeMap::new();
                for m in col.children_named("Member") {
                    if let (Some(mn), Some(mv)) = (m.attr("name"), m.attr("value")) {
                        if let Ok(v) = mv.parse::<i64>() {
                            members.insert(mn.to_string(), v);
                        }
                    }
                }
                Self::Enum(members)
            }
            other => Self::Other(other.to_string()),
        };
        Some((name, parsed))
    }

    /// Parses a single column type from `conformance/format/column-types.json`.
    pub fn from_json_value(v: &Value) -> Option<Self> {
        if let Some(s) = v.as_str() {
            return Some(match s {
                "int" => Self::Int,
                "decimal" => Self::Decimal,
                "double" => Self::Double,
                "float" => Self::Float,
                "bool" => Self::Bool,
                "char" => Self::Char,
                "text" => Self::Text,
                "uuid" => Self::Uuid,
                other => Self::Other(other.to_string()),
            });
        }
        if let Some(obj) = v.as_object() {
            if let Some(enum_obj) = obj.get("enum").and_then(Value::as_object) {
                let mut members = BTreeMap::new();
                for (k, mv) in enum_obj {
                    if let Some(n) = mv.as_i64() {
                        members.insert(k.clone(), n);
                    }
                }
                return Some(Self::Enum(members));
            }
        }
        None
    }
}

/// Extracts column types from a table's `<Schema>` element.
pub fn parse_schema_manifest(schema: &Element) -> TableColumnTypes {
    let mut out = BTreeMap::new();
    for col in schema.children_named("Column") {
        if let Some((name, ct)) = ColumnType::from_manifest_column(col) {
            out.insert(name, ct);
        }
    }
    out
}

/// Parses one dataset section of `conformance/format/column-types.json`.
pub fn parse_column_types_json(section: &Value) -> DatabaseColumnTypes {
    let mut db_types = BTreeMap::new();
    let Some(tables) = section.as_object() else {
        return db_types;
    };
    for (table, cols_val) in tables {
        let Some(cols_obj) = cols_val.as_object() else {
            continue;
        };
        let mut table_types = BTreeMap::new();
        for (col_name, col_val) in cols_obj {
            if let Some(ct) = ColumnType::from_json_value(col_val) {
                table_types.insert(col_name.clone(), ct);
            }
        }
        db_types.insert(table.clone(), table_types);
    }
    db_types
}
