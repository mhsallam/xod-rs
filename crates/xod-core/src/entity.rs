use std::collections::BTreeMap;

use crate::database::{Database, FieldValue, Row};
use crate::error::{Result, XodError};

/// Strongly-typed entity mapping for XOD tables, giving Rust callers a POCO-style API
/// alongside SQL queries.
pub trait XodEntity: Sized {
    /// Full XOD table name (e.g. `"Shop.Customer"`).
    fn table_name() -> &'static str;

    /// Entity XML/JSON element name (e.g. `"Customer"`).
    fn entity_name() -> &'static str {
        Self::table_name()
            .rsplit('.')
            .next()
            .unwrap_or(Self::table_name())
    }

    /// Serializes this entity into field name -> optional invariant scalar text.
    fn to_fields(&self) -> BTreeMap<String, Option<String>>;

    /// Deserializes a decoded XOD [`Row`] into `Self`.
    fn from_row(row: &Row) -> Result<Self>;

    /// Returns the table schema specification for [`XodEngine`](crate::XodEngine) registration.
    #[cfg(feature = "write")]
    fn table_spec() -> crate::engine::TableSpec;
}

/// Helper to read a scalar string field or attribute from a [`Row`].
pub fn row_field_str<'a>(row: &'a Row, name: &str) -> Option<&'a str> {
    if let Some((_, fv)) = row
        .fields
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        return match fv {
            FieldValue::Null | FieldValue::Locked => None,
            FieldValue::Scalar(s) | FieldValue::Cdata(s) => Some(s.as_str()),
            FieldValue::Encrypted { decrypted } => Some(decrypted.as_str()),
            _ => None,
        };
    }
    row.attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Helper trait for parsing/formatting typed Rust fields in [`XodEntity`].
pub trait XodField: Sized {
    fn xod_column_type() -> crate::schema::ColumnType;
    fn to_xod_field(&self) -> Option<String>;
    fn from_xod_field(raw: Option<&str>, field_name: &str) -> Result<Self>;
}

impl XodField for i64 {
    fn xod_column_type() -> crate::schema::ColumnType {
        crate::schema::ColumnType::Int
    }
    fn to_xod_field(&self) -> Option<String> {
        Some(self.to_string())
    }
    fn from_xod_field(raw: Option<&str>, field_name: &str) -> Result<Self> {
        raw.unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| XodError::InvalidDatabase(format!("invalid i64 for '{field_name}'")))
    }
}

impl XodField for i32 {
    fn xod_column_type() -> crate::schema::ColumnType {
        crate::schema::ColumnType::Int
    }
    fn to_xod_field(&self) -> Option<String> {
        Some(self.to_string())
    }
    fn from_xod_field(raw: Option<&str>, field_name: &str) -> Result<Self> {
        raw.unwrap_or("0")
            .parse::<i32>()
            .map_err(|_| XodError::InvalidDatabase(format!("invalid i32 for '{field_name}'")))
    }
}

impl XodField for f64 {
    fn xod_column_type() -> crate::schema::ColumnType {
        crate::schema::ColumnType::Double
    }
    fn to_xod_field(&self) -> Option<String> {
        Some(self.to_string())
    }
    fn from_xod_field(raw: Option<&str>, field_name: &str) -> Result<Self> {
        raw.unwrap_or("0")
            .parse::<f64>()
            .map_err(|_| XodError::InvalidDatabase(format!("invalid f64 for '{field_name}'")))
    }
}

impl XodField for bool {
    fn xod_column_type() -> crate::schema::ColumnType {
        crate::schema::ColumnType::Bool
    }
    fn to_xod_field(&self) -> Option<String> {
        Some(if *self { "true" } else { "false" }.to_string())
    }
    fn from_xod_field(raw: Option<&str>, field_name: &str) -> Result<Self> {
        match raw.unwrap_or("false").to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(XodError::InvalidDatabase(format!(
                "invalid bool for '{field_name}'"
            ))),
        }
    }
}

impl XodField for String {
    fn xod_column_type() -> crate::schema::ColumnType {
        crate::schema::ColumnType::Text
    }
    fn to_xod_field(&self) -> Option<String> {
        Some(self.clone())
    }
    fn from_xod_field(raw: Option<&str>, _field_name: &str) -> Result<Self> {
        Ok(raw.unwrap_or("").to_string())
    }
}

impl<T: XodField> XodField for Option<T> {
    fn xod_column_type() -> crate::schema::ColumnType {
        T::xod_column_type()
    }
    fn to_xod_field(&self) -> Option<String> {
        self.as_ref().and_then(T::to_xod_field)
    }
    fn from_xod_field(raw: Option<&str>, field_name: &str) -> Result<Self> {
        match raw {
            None => Ok(None),
            Some(s) => Ok(Some(T::from_xod_field(Some(s), field_name)?)),
        }
    }
}

impl Database {
    /// Decodes all rows of table `T::table_name()` into strongly-typed Rust structs.
    pub fn select<T: XodEntity>(&self) -> Result<Vec<T>> {
        let Some(table) = self.tables.get(T::table_name()).or_else(|| {
            self.tables.iter().find_map(|(k, v)| {
                let short = k.rsplit('.').next().unwrap_or(k.as_str());
                if short.eq_ignore_ascii_case(T::entity_name()) {
                    Some(v)
                } else {
                    None
                }
            })
        }) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(table.rows.len());
        for r in &table.rows {
            out.push(T::from_row(r)?);
        }
        Ok(out)
    }

    /// Returns the first row of `T` matching `predicate`, if any.
    pub fn find<T: XodEntity, F: FnMut(&T) -> bool>(&self, mut predicate: F) -> Result<Option<T>> {
        for item in self.select::<T>()? {
            if predicate(&item) {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// Counts all rows of `T` in the database.
    pub fn count<T: XodEntity>(&self) -> usize {
        self.tables
            .get(T::table_name())
            .or_else(|| {
                self.tables.iter().find_map(|(k, v)| {
                    let short = k.rsplit('.').next().unwrap_or(k.as_str());
                    if short.eq_ignore_ascii_case(T::entity_name()) {
                        Some(v)
                    } else {
                        None
                    }
                })
            })
            .map(|t| t.rows.len())
            .unwrap_or(0)
    }
}

/// Declarative macro to implement [`XodEntity`] for a Rust struct with zero proc-macro overhead.
///
/// ```ignore
/// xod_core::define_xod_entity!(
///     struct Customer => "Shop.Customer" {
///         id: i64 => "Id" [key, autonumber],
///         email: String => "Email" [required, unique],
///         name: String => "Name" [required],
///         city: Option<String> => "City" [indexed],
///     }
/// );
/// ```
#[cfg(feature = "write")]
#[macro_export]
macro_rules! define_xod_entity {
    (
        $(#[$meta:meta])*
        $vis:vis struct $struct_name:ident => $table_name:literal {
            $(
                $field:ident : $ty:ty => $col_name:literal $( [ $( $flag:ident ),* $(,)? ] )?
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $struct_name {
            $( pub $field: $ty, )*
        }

        impl $crate::entity::XodEntity for $struct_name {
            fn table_name() -> &'static str {
                $table_name
            }

            fn to_fields(&self) -> ::std::collections::BTreeMap<String, Option<String>> {
                let mut m = ::std::collections::BTreeMap::new();
                $(
                    m.insert(
                        $col_name.to_string(),
                        <$ty as $crate::entity::XodField>::to_xod_field(&self.$field),
                    );
                )*
                m
            }

            fn from_row(row: &$crate::Row) -> $crate::Result<Self> {
                Ok(Self {
                    $(
                        $field: <$ty as $crate::entity::XodField>::from_xod_field(
                            $crate::entity::row_field_str(row, $col_name),
                            $col_name,
                        )?,
                    )*
                })
            }

            fn table_spec() -> $crate::engine::TableSpec {
                let mut columns = Vec::new();
                $(
                    #[allow(unused_mut)]
                    let mut col = $crate::engine::ColumnSpec::new(
                        $col_name,
                        <$ty as $crate::entity::XodField>::xod_column_type(),
                    );
                    $($(
                        col = $crate::define_xod_entity!(@flag col, $flag);
                    )*)?
                    columns.push(col);
                )*
                $crate::engine::TableSpec {
                    table_name: $table_name.to_string(),
                    entity_name: Self::entity_name().to_string(),
                    columns,
                    cascades: Vec::new(),
                }
            }
        }
    };
    (@flag $col:ident, key) => { $col.key() };
    (@flag $col:ident, autonumber) => { $col.autonumber() };
    (@flag $col:ident, required) => { $col.required() };
    (@flag $col:ident, unique) => { $col.unique() };
    (@flag $col:ident, indexed) => { $col.indexed() };
}

#[cfg(not(feature = "write"))]
#[macro_export]
macro_rules! define_xod_entity {
    (
        $(#[$meta:meta])*
        $vis:vis struct $struct_name:ident => $table_name:literal {
            $(
                $field:ident : $ty:ty => $col_name:literal $( [ $( $flag:ident ),* $(,)? ] )?
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $struct_name {
            $( pub $field: $ty, )*
        }

        impl $crate::entity::XodEntity for $struct_name {
            fn table_name() -> &'static str {
                $table_name
            }

            fn to_fields(&self) -> ::std::collections::BTreeMap<String, Option<String>> {
                let mut m = ::std::collections::BTreeMap::new();
                $(
                    m.insert(
                        $col_name.to_string(),
                        <$ty as $crate::entity::XodField>::to_xod_field(&self.$field),
                    );
                )*
                m
            }

            fn from_row(row: &$crate::Row) -> $crate::Result<Self> {
                Ok(Self {
                    $(
                        $field: <$ty as $crate::entity::XodField>::from_xod_field(
                            $crate::entity::row_field_str(row, $col_name),
                            $col_name,
                        )?,
                    )*
                })
            }
        }
    };
}
