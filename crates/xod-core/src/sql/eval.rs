use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::database::{Database, FieldValue, Row};
use crate::index::{norm_key, ordinal_cmp};
use crate::schema::ColumnType;
use crate::sql::ast::*;
use crate::sql::datetime::{SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz};
use crate::sql::functions::{eval_cast, eval_like, eval_scalar_function};
use crate::sql::types::{
    compare_values, group_key, types_comparable, DatabaseSqlSchema, SqlColumnSchema, SqlType,
    SqlValue, TableSqlSchema,
};
use crate::sql::{default_now_utc, QueryOptions, SqlColumn, SqlError, SqlParams, SqlResult, SqlWarning};

/// A single bound source in a query's FROM / JOIN list.
#[derive(Debug, Clone)]
enum SourceBinding {
    /// A real table in the database.
    Table {
        alias: String,
        table_name: String,
    },
    /// A derived table `(SELECT ...) AS alias`.
    Derived {
        alias: String,
        columns: Vec<SqlColumn>,
    },
}

impl SourceBinding {
    fn alias(&self) -> &str {
        match self {
            Self::Table { alias, .. } | Self::Derived { alias, .. } => alias,
        }
    }
}

/// One row value for a single source in `ScopeRow`.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone)]
enum SourceRow<'a> {
    TableRow {
        table_name: &'a str,
        row_idx: usize,
    },
    DerivedRow(Vec<SqlValue>),
    /// Unmatched row from a LEFT JOIN.
    NullRow,
}

#[derive(Debug, Clone)]
enum ScopeRow<'a> {
    /// Zero-allocation fast path for single-table queries (no `Vec` heap allocation per row!).
    Single(SourceRow<'a>),
    /// General multi-source row for joined queries.
    Multi(Vec<SourceRow<'a>>),
}

impl<'a> ScopeRow<'a> {
    #[inline]
    fn get(&self, idx: usize) -> &SourceRow<'a> {
        match self {
            Self::Single(r) => r,
            Self::Multi(v) => &v[idx],
        }
    }

    fn into_vec_with_push(self, next: SourceRow<'a>) -> Self {
        match self {
            Self::Single(first) => Self::Multi(vec![first, next]),
            Self::Multi(mut v) => {
                v.push(next);
                Self::Multi(v)
            }
        }
    }

    fn clone_with_push(&self, next: SourceRow<'a>) -> Self {
        match self {
            Self::Single(first) => Self::Multi(vec![first.clone(), next]),
            Self::Multi(v) => {
                let mut nv = Vec::with_capacity(v.len() + 1);
                nv.extend_from_slice(v);
                nv.push(next);
                Self::Multi(nv)
            }
        }
    }

    fn nulls(len: usize) -> Self {
        if len == 1 {
            Self::Single(SourceRow::NullRow)
        } else {
            Self::Multi(vec![SourceRow::NullRow; len])
        }
    }
}

struct EvalContext<'a> {
    db: &'a Database,
    schema: DatabaseSqlSchema,
    params: SqlParams,
    now_utc: SqlTimestampTz,
    warnings: RefCell<Vec<SqlWarning>>,
    warned_locked: RefCell<HashSet<String>>,
}

impl<'a> EvalContext<'a> {
    fn new(db: &'a Database, options: QueryOptions<'_>) -> Self {
        let mut schema = DatabaseSqlSchema::new();
        // Seed from embedded <Schema> manifests first
        for (table_name, table) in &db.tables {
            if let Some(ref manifest) = table.manifest {
                let mut cols = Vec::new();
                for (col_name, ct) in manifest {
                    let (sql_type, is_float32) = column_type_to_sql(ct);
                    cols.push(SqlColumnSchema {
                        name: col_name.clone(),
                        sql_type,
                        is_float32,
                        crypto: None,
                    });
                }
                schema.insert(table_name.clone(), TableSqlSchema { columns: cols });
            }
        }
        // Apply explicit overrides if provided
        if let Some(ov) = options.schema {
            for (t, ts) in ov {
                schema.insert(t.clone(), ts.clone());
            }
        }
        Self {
            db,
            schema,
            params: options.params,
            now_utc: options.now_utc.unwrap_or_else(default_now_utc),
            warnings: RefCell::new(Vec::new()),
            warned_locked: RefCell::new(HashSet::new()),
        }
    }

    fn resolve_param(&self, name: &Option<String>, pos_index: usize) -> Result<SqlValue, SqlError> {
        match name {
            Some(n) => self
                .params
                .named
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.clone())
                .ok_or_else(|| SqlError::param_err(format!("unbound parameter '@{n}'"))),
            None => self
                .params
                .positional
                .get(pos_index)
                .cloned()
                .ok_or_else(|| {
                    SqlError::param_err(format!("missing positional parameter #{}", pos_index + 1))
                }),
        }
    }

    fn warn_locked(&self, table: &str, col: &str) {
        let key = format!("{table}.{col}");
        if self.warned_locked.borrow_mut().insert(key.clone()) {
            self.warnings.borrow_mut().push(SqlWarning {
                code: "XQ008",
                message: format!("encrypted column {key} read without key"),
            });
        }
    }

    /// Resolves a table name (full name or unique short name, case-insensitive per D2).
    fn resolve_table(&self, name: &str) -> Result<String, SqlError> {
        // Exact case-insensitive match against full name
        let full_matches: Vec<&String> = self
            .db
            .tables
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(name))
            .collect();
        if full_matches.len() == 1 {
            return Ok(full_matches[0].clone());
        }
        if full_matches.len() > 1 {
            return Err(SqlError::ambiguous(format!("ambiguous table '{name}'")));
        }

        // Short name (segment after last '.')
        let short_matches: Vec<&String> = self
            .db
            .tables
            .keys()
            .filter(|k| {
                let short = k.rsplit('.').next().unwrap_or(k.as_str());
                short.eq_ignore_ascii_case(name)
            })
            .collect();
        match short_matches.len() {
            0 => Err(SqlError::unknown_table(name)),
            1 => Ok(short_matches[0].clone()),
            _ => {
                let list = short_matches
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(SqlError::ambiguous(format!(
                    "table '{name}' is ambiguous: {list}"
                )))
            }
        }
    }

    fn column_schema(&self, table: &str, col: &str) -> Option<&SqlColumnSchema> {
        self.schema.get(table).and_then(|ts| ts.find_column(col))
    }

    /// Checks whether a table has a scalar/collection column OR a reference field with `name`.
    fn table_has_member(&self, table: &str, name: &str) -> bool {
        if self.column_schema(table, name).is_some() {
            return true;
        }
        if let Some(t) = self.db.tables.get(table) {
            for r in &t.rows {
                if r.attrs.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
                    || r.fields.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
                {
                    return true;
                }
            }
        }
        false
    }

    /// Finds the target table of a relationship property (`SingleRef` or `MultiRef`) on `table`.
    fn relation_target_table(&self, table: &str, prop: &str) -> Option<String> {
        let t = self.db.tables.get(table)?;
        for r in &t.rows {
            if let Some((_, fv)) = r.fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(prop)) {
                match fv {
                    FieldValue::SingleRef { target, .. } => return Some(target.table.clone()),
                    FieldValue::MultiRef { targets, .. } => {
                        if let Some(first) = targets.first() {
                            return Some(first.table.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// Reads a typed scalar/collection value from a database row.
    fn read_row_column(&self, table_name: &str, row: &Row, col_name: &str) -> SqlValue {
        let schema_col = self.column_schema(table_name, col_name);
        let sql_type = schema_col.map(|c| c.sql_type).unwrap_or(SqlType::Text);
        let is_float32 = schema_col.map(|c| c.is_float32).unwrap_or(false);

        // Check fields first
        if let Some((_, fv)) = row
            .fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(col_name))
        {
            return match fv {
                FieldValue::Null => SqlValue::Null,
                FieldValue::Locked => {
                    self.warn_locked(table_name, col_name);
                    SqlValue::Null
                }
                FieldValue::Encrypted { decrypted } => {
                    SqlValue::parse_stored(decrypted, sql_type, is_float32)
                        .unwrap_or_else(|| SqlValue::Text(decrypted.clone()))
                }
                FieldValue::Scalar(s) | FieldValue::Cdata(s) => {
                    SqlValue::parse_stored(s, sql_type, is_float32).unwrap_or(SqlValue::Null)
                }
                FieldValue::List(items) => SqlValue::Array(items.clone()),
                FieldValue::Map(m) => {
                    let mut map = BTreeMap::new();
                    for (k, v) in &m.entries {
                        map.insert(k.clone(), v.clone());
                    }
                    SqlValue::Map(map)
                }
                FieldValue::SingleRef { .. } | FieldValue::MultiRef { .. } => SqlValue::Null,
            };
        }

        // Check attributes
        if let Some((_, val)) = row
            .attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(col_name))
        {
            return SqlValue::parse_stored(val, sql_type, is_float32).unwrap_or(SqlValue::Null);
        }

        SqlValue::Null
    }
}

fn column_type_to_sql(ct: &ColumnType) -> (SqlType, bool) {
    match ct {
        ColumnType::Int => (SqlType::Integer, false),
        ColumnType::Decimal => (SqlType::Decimal, false),
        ColumnType::Double => (SqlType::Double, false),
        ColumnType::Float => (SqlType::Double, true),
        ColumnType::Bool => (SqlType::Boolean, false),
        ColumnType::Char | ColumnType::Text | ColumnType::Enum(_) => (SqlType::Text, false),
        ColumnType::Uuid => (SqlType::Uuid, false),
        ColumnType::Other(s) => match s.as_str() {
            "datetime" => (SqlType::Timestamp, false),
            "datetimeoffset" => (SqlType::Timestamptz, false),
            "dateonly" => (SqlType::Date, false),
            "timeonly" => (SqlType::Time, false),
            "timespan" => (SqlType::Interval, false),
            "array" => (SqlType::Array, false),
            "map" => (SqlType::Map, false),
            _ => (SqlType::Text, false),
        },
    }
}

pub fn execute_query_with_options(
    db: &Database,
    query: &Query,
    options: QueryOptions<'_>,
) -> Result<SqlResult, SqlError> {
    let ctx = EvalContext::new(db, options);
    if query.explain {
        return eval_explain(&ctx, query);
    }
    let mut res = eval_query(&ctx, query, None)?;
    res.warnings = ctx.warnings.into_inner();
    Ok(res)
}

fn eval_explain(ctx: &EvalContext<'_>, query: &Query) -> Result<SqlResult, SqlError> {
    let mut lines: Vec<Vec<SqlValue>> = Vec::new();
    match &query.from {
        FromSource::Table { name, alias } => {
            let table_name = ctx.resolve_table(name)?;
            let bind_alias = alias
                .clone()
                .unwrap_or_else(|| table_name.rsplit('.').next().unwrap_or(&table_name).to_string());
            let total = ctx.db.tables[&table_name].rows.len();
            let short = table_name.rsplit('.').next().unwrap_or(&table_name);
            let plan = if query.joins.is_empty() {
                query
                    .where_clause
                    .as_ref()
                    .and_then(|w| try_index_lookup(ctx, &table_name, &bind_alias, w))
            } else {
                None
            };
            let line = match plan {
                Some(p) => format!(
                    "index {short}.{} ({}) -> {} rows",
                    p.prop,
                    p.op_desc,
                    p.indices.len()
                ),
                None => format!("scan {short} ({total} rows)"),
            };
            lines.push(vec![SqlValue::Text(line)]);
        }
        FromSource::Subquery { alias, .. } => {
            lines.push(vec![SqlValue::Text(format!("subquery {alias}"))]);
        }
        FromSource::Collection {
            qualifier,
            collection,
            ..
        } => {
            lines.push(vec![SqlValue::Text(format!(
                "collection {qualifier}.{collection}"
            ))]);
        }
    }
    for j in &query.joins {
        let kind = match j.kind {
            JoinKind::Inner => "inner join",
            JoinKind::Left => "left join",
            JoinKind::Cross => "cross join",
        };
        let desc = match &j.source {
            FromSource::Table { name, .. } => {
                let tn = ctx.resolve_table(name)?;
                let total = ctx.db.tables[&tn].rows.len();
                let short = tn.rsplit('.').next().unwrap_or(&tn);
                format!("{kind} scan {short} ({total} rows)")
            }
            FromSource::Collection {
                qualifier,
                collection,
                ..
            } => format!("{kind} collection {qualifier}.{collection}"),
            FromSource::Subquery { alias, .. } => format!("{kind} subquery {alias}"),
        };
        lines.push(vec![SqlValue::Text(desc)]);
    }
    Ok(SqlResult {
        columns: vec![SqlColumn {
            name: "plan".to_string(),
            sql_type: SqlType::Text,
        }],
        rows: lines,
        warnings: Vec::new(),
    })
}

struct OuterScope<'a, 'db> {
    bindings: &'a [SourceBinding],
    row: &'a ScopeRow<'db>,
}

fn eval_query<'db>(
    ctx: &EvalContext<'db>,
    query: &Query,
    outer: Option<&OuterScope<'_, 'db>>,
) -> Result<SqlResult, SqlError> {
    let mut bindings: Vec<SourceBinding> = Vec::new();
    let mut rows: Vec<ScopeRow<'db>> = Vec::new();

    // 1. Evaluate FROM source
    match &query.from {
        FromSource::Table { name, alias } => {
            let table_name = ctx.resolve_table(name)?;
            let bind_alias = alias
                .clone()
                .unwrap_or_else(|| table_name.rsplit('.').next().unwrap_or(&table_name).to_string());
            let (table_key, table) = ctx.db.tables.get_key_value(&table_name).unwrap();
            let t_ref: &'db str = table_key.as_str();

            // Index fast-path (PLAN-045 §10): for a single-table query with an indexed predicate
            // (=, <, <=, >, >=, BETWEEN, IN), narrow candidate rows via .xidx.
            let candidate_indices = if query.joins.is_empty() {
                query
                    .where_clause
                    .as_ref()
                    .and_then(|w| try_index_lookup(ctx, &table_name, &bind_alias, w))
                    .map(|p| p.indices)
            } else {
                None
            };

            if let Some(indices) = candidate_indices {
                rows.reserve(indices.len());
                for idx in indices {
                    rows.push(ScopeRow::Single(SourceRow::TableRow {
                        table_name: t_ref,
                        row_idx: idx,
                    }));
                }
            } else {
                rows.reserve(table.rows.len());
                for idx in 0..table.rows.len() {
                    rows.push(ScopeRow::Single(SourceRow::TableRow {
                        table_name: t_ref,
                        row_idx: idx,
                    }));
                }
            }
            bindings.push(SourceBinding::Table {
                alias: bind_alias,
                table_name,
            });
        }
        FromSource::Subquery { query: sub, alias } => {
            let sub_res = eval_query(ctx, sub, outer)?;
            rows.reserve(sub_res.rows.len());
            for r in sub_res.rows {
                rows.push(ScopeRow::Single(SourceRow::DerivedRow(r)));
            }
            bindings.push(SourceBinding::Derived {
                alias: alias.clone(),
                columns: sub_res.columns,
            });
        }
        FromSource::Collection {
            qualifier,
            collection,
            alias,
        } => {
            let outer_scope = outer.ok_or_else(|| {
                SqlError::unknown_column(&format!("{qualifier}.{collection}"))
            })?;
            let (parent_table, parent_row_opt) =
                lookup_alias_in_bindings(outer_scope.bindings, outer_scope.row, qualifier)?;
            let target_table = ctx
                .relation_target_table(&parent_table, collection)
                .unwrap_or_default();
            let bind_alias = alias.clone().unwrap_or_else(|| collection.clone());
            if let Some(SourceRow::TableRow {
                table_name: pt,
                row_idx,
            }) = parent_row_opt
            {
                let parent_row = &ctx.db.tables[pt].rows[row_idx];
                if let Some((_, FieldValue::MultiRef { targets, .. })) = parent_row
                    .fields
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(collection))
                {
                    for tgt in targets {
                        let t_ref: &'db str = ctx
                            .db
                            .tables
                            .get_key_value(&tgt.table)
                            .unwrap()
                            .0
                            .as_str();
                        rows.push(ScopeRow::Single(SourceRow::TableRow {
                            table_name: t_ref,
                            row_idx: tgt.row_index,
                        }));
                    }
                }
            }
            bindings.push(SourceBinding::Table {
                alias: bind_alias,
                table_name: target_table,
            });
        }
    }

    // 2. Evaluate JOINs
    for join in &query.joins {
        match &join.source {
            FromSource::Table { name, alias } => {
                let table_name = ctx.resolve_table(name)?;
                let bind_alias = alias.clone().unwrap_or_else(|| {
                    table_name
                        .rsplit('.')
                        .next()
                        .unwrap_or(&table_name)
                        .to_string()
                });
                let (table_key, right_table) = ctx.db.tables.get_key_value(&table_name).unwrap();
                let t_ref: &'db str = table_key.as_str();
                let right_len = right_table.rows.len();
                bindings.push(SourceBinding::Table {
                    alias: bind_alias,
                    table_name,
                });

                let mut next_rows = Vec::new();
                for left in rows {
                    let mut matched = false;
                    for ridx in 0..right_len {
                        let cand = left.clone_with_push(SourceRow::TableRow {
                            table_name: t_ref,
                            row_idx: ridx,
                        });
                        let ok = match &join.on {
                            Some(on_expr) => eval_predicate(ctx, on_expr, &bindings, &cand, outer)?,
                            None => true,
                        };
                        if ok {
                            matched = true;
                            next_rows.push(cand);
                        }
                    }
                    if !matched && join.kind == JoinKind::Left {
                        next_rows.push(left.into_vec_with_push(SourceRow::NullRow));
                    }
                }
                rows = next_rows;
            }
            FromSource::Subquery { query: sub, alias } => {
                let sub_res = eval_query(ctx, sub, outer)?;
                bindings.push(SourceBinding::Derived {
                    alias: alias.clone(),
                    columns: sub_res.columns,
                });
                let mut next_rows = Vec::new();
                for left in rows {
                    let mut matched = false;
                    for r in &sub_res.rows {
                        let cand = left.clone_with_push(SourceRow::DerivedRow(r.clone()));
                        let ok = match &join.on {
                            Some(on_expr) => eval_predicate(ctx, on_expr, &bindings, &cand, outer)?,
                            None => true,
                        };
                        if ok {
                            matched = true;
                            next_rows.push(cand);
                        }
                    }
                    if !matched && join.kind == JoinKind::Left {
                        next_rows.push(left.into_vec_with_push(SourceRow::NullRow));
                    }
                }
                rows = next_rows;
            }
            FromSource::Collection {
                qualifier,
                collection,
                alias,
            } => {
                let (parent_idx, parent_table) = find_table_binding(&bindings, qualifier)?;
                let target_table = ctx
                    .relation_target_table(&parent_table, collection)
                    .ok_or_else(|| {
                        SqlError::unknown_column(&format!("{qualifier}.{collection}"))
                    })?;
                let bind_alias = alias.clone().unwrap_or_else(|| collection.clone());
                bindings.push(SourceBinding::Table {
                    alias: bind_alias,
                    table_name: target_table,
                });

                let mut next_rows = Vec::new();
                for left in rows {
                    let mut matched = false;
                    if let SourceRow::TableRow {
                        table_name: pt,
                        row_idx,
                    } = *left.get(parent_idx)
                    {
                        let parent_row = &ctx.db.tables[pt].rows[row_idx];
                        if let Some((_, FieldValue::MultiRef { targets, .. })) = parent_row
                            .fields
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(collection))
                        {
                            for tgt in targets {
                                let t_ref: &'db str = ctx
                                    .db
                                    .tables
                                    .get_key_value(&tgt.table)
                                    .unwrap()
                                    .0
                                    .as_str();
                                let cand = left.clone_with_push(SourceRow::TableRow {
                                    table_name: t_ref,
                                    row_idx: tgt.row_index,
                                });
                                let ok = match &join.on {
                                    Some(on_expr) => {
                                        eval_predicate(ctx, on_expr, &bindings, &cand, outer)?
                                    }
                                    None => true,
                                };
                                if ok {
                                    matched = true;
                                    next_rows.push(cand);
                                }
                            }
                        }
                    }
                    if !matched && join.kind == JoinKind::Left {
                        next_rows.push(left.into_vec_with_push(SourceRow::NullRow));
                    }
                }
                rows = next_rows;
            }
        }
    }

    // 3. Expand SELECT items (handle * and alias.*)
    let select_items = expand_select_items(ctx, &query.items, &bindings)?;

    // 4. Static type-check & column metadata inference
    let columns: Vec<SqlColumn> = select_items
        .iter()
        .map(|(expr, alias)| {
            let (inferred_name, sql_type) = infer_expr_meta(ctx, expr, &bindings, outer)?;
            Ok(SqlColumn {
                name: alias.clone().unwrap_or(inferred_name),
                sql_type,
            })
        })
        .collect::<Result<Vec<_>, SqlError>>()?;

    // Validate WHERE expression types even if table is empty
    if let Some(ref w) = query.where_clause {
        let _ = infer_expr_meta(ctx, w, &bindings, outer)?;
    }

    // 5. Filter WHERE
    if let Some(ref w) = query.where_clause {
        let mut filtered = Vec::with_capacity(rows.len());
        for row in rows {
            if eval_predicate(ctx, w, &bindings, &row, outer)? {
                filtered.push(row);
            }
        }
        rows = filtered;
    }

    // 6. Determine if this is an aggregate query
    let is_aggregate = !query.group_by.is_empty()
        || select_items.iter().any(|(e, _)| contains_aggregate(e))
        || query.having.as_ref().is_some_and(contains_aggregate);

    let mut out_rows: Vec<(Vec<SqlValue>, Vec<SqlValue>)> = Vec::new(); // (projected, order_keys)

    if is_aggregate {
        // Validate XQ006: every non-aggregated path in SELECT/HAVING must be in GROUP BY
        for (e, _) in &select_items {
            validate_grouped_expr(e, &query.group_by)?;
        }
        if let Some(ref h) = query.having {
            validate_grouped_expr(h, &query.group_by)?;
        }

        // Partition rows into groups preserving insertion order (O(1) HashMap lookup, no BTreeMap overhead)
        let mut group_order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<ScopeRow<'db>>> = HashMap::new();

        if query.group_by.is_empty() {
            // Single global group (even when 0 input rows!)
            group_order.push(String::new());
            groups.insert(String::new(), rows);
        } else if query.group_by.len() == 1 {
            let ge = &query.group_by[0];
            for row in rows {
                let v = eval_expr(ctx, ge, &bindings, &row, outer, None)?;
                let gk = group_key(&v);
                if let Some(vec) = groups.get_mut(&gk) {
                    vec.push(row);
                } else {
                    group_order.push(gk.clone());
                    groups.insert(gk, vec![row]);
                }
            }
        } else {
            let mut key_parts = Vec::with_capacity(query.group_by.len());
            for row in rows {
                key_parts.clear();
                for ge in &query.group_by {
                    let v = eval_expr(ctx, ge, &bindings, &row, outer, None)?;
                    key_parts.push(group_key(&v));
                }
                let gk = key_parts.join("\x1f");
                if let Some(vec) = groups.get_mut(&gk) {
                    vec.push(row);
                } else {
                    group_order.push(gk.clone());
                    groups.insert(gk, vec![row]);
                }
            }
        }

        for gk in group_order {
            let group_rows = groups.remove(&gk).unwrap_or_default();
            let rep = group_rows
                .first()
                .cloned()
                .unwrap_or_else(|| ScopeRow::nulls(bindings.len()));
            if let Some(ref h) = query.having {
                let hv = eval_expr(ctx, h, &bindings, &rep, outer, Some(&group_rows))?;
                if !matches!(hv, SqlValue::Bool(true)) {
                    continue;
                }
            }
            let mut proj = Vec::with_capacity(select_items.len());
            for (e, _) in &select_items {
                proj.push(eval_expr(
                    ctx,
                    e,
                    &bindings,
                    &rep,
                    outer,
                    Some(&group_rows),
                )?);
            }
            let mut order_keys = Vec::with_capacity(query.order_by.len());
            for oi in &query.order_by {
                order_keys.push(eval_order_expr(
                    ctx,
                    &oi.expr,
                    &columns,
                    &proj,
                    &bindings,
                    &rep,
                    outer,
                    Some(&group_rows),
                )?);
            }
            out_rows.push((proj, order_keys));
        }
    } else {
        for row in rows {
            let mut proj = Vec::with_capacity(select_items.len());
            for (e, _) in &select_items {
                proj.push(eval_expr(ctx, e, &bindings, &row, outer, None)?);
            }
            let mut order_keys = Vec::with_capacity(query.order_by.len());
            for oi in &query.order_by {
                order_keys.push(eval_order_expr(
                    ctx,
                    &oi.expr,
                    &columns,
                    &proj,
                    &bindings,
                    &row,
                    outer,
                    None,
                )?);
            }
            out_rows.push((proj, order_keys));
        }
    }

    // 7. DISTINCT
    if query.distinct {
        let mut seen = HashSet::new();
        out_rows.retain(|(proj, _)| {
            let k = proj
                .iter()
                .map(group_key)
                .collect::<Vec<_>>()
                .join("\x1f");
            seen.insert(k)
        });
    }

    // 8. ORDER BY (stable sort!)
    if !query.order_by.is_empty() {
        let order_specs = &query.order_by;
        out_rows.sort_by(|(_, ka), (_, kb)| {
            for (idx, spec) in order_specs.iter().enumerate() {
                let va = &ka[idx];
                let vb = &kb[idx];
                let nulls_first = spec.nulls_first.unwrap_or(spec.desc);
                let ord = match (va.is_null(), vb.is_null()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => {
                        if nulls_first {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        }
                    }
                    (false, true) => {
                        if nulls_first {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        }
                    }
                    (false, false) => {
                        let base = compare_values(va, vb).unwrap_or(Ordering::Equal);
                        if spec.desc {
                            base.reverse()
                        } else {
                            base
                        }
                    }
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }

    // 9. OFFSET & LIMIT
    let offset = query.offset.unwrap_or(0);
    let iter = out_rows.into_iter().skip(offset).map(|(p, _)| p);
    let final_rows: Vec<Vec<SqlValue>> = match query.limit {
        Some(lim) => iter.take(lim).collect(),
        None => iter.collect(),
    };

    Ok(SqlResult {
        columns,
        rows: final_rows,
        warnings: Vec::new(),
    })
}

struct IndexPlan {
    prop: String,
    op_desc: &'static str,
    indices: Vec<usize>,
}

fn try_index_lookup(
    ctx: &EvalContext<'_>,
    table_name: &str,
    alias: &str,
    expr: &Expr,
) -> Option<IndexPlan> {
    let idx = ctx.db.indexes.get(table_name)?;
    let table = ctx.db.tables.get(table_name)?;
    let manifest = table.manifest.as_ref()?;

    let mut conjuncts = Vec::new();
    collect_and_conjuncts(expr, &mut conjuncts);

    let mut best: Option<IndexPlan> = None;
    let consider = |best: &mut Option<IndexPlan>, cand: IndexPlan| {
        let take = match best {
            None => true,
            Some(b) => cand.indices.len() < b.indices.len(),
        };
        if take {
            *best = Some(cand);
        }
    };

    for c in conjuncts {
        match c {
            Expr::Binary { op, left, right }
                if matches!(
                    op,
                    BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) =>
            {
                let (col_name, eff_op, lit_text) = match (
                    extract_col_name(left, alias),
                    extract_literal_or_param_text(ctx, right),
                ) {
                    (Some(col), Some(lit)) => (col, *op, lit),
                    _ => match (
                        extract_col_name(right, alias),
                        extract_literal_or_param_text(ctx, left),
                    ) {
                        (Some(col), Some(lit)) => (col, flip_cmp_op(*op), lit),
                        _ => continue,
                    },
                };

                let Some((prop_name, bucket)) = idx
                    .properties
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(col_name))
                else {
                    continue;
                };
                let Some(col_type) = manifest.get(prop_name) else {
                    continue;
                };
                // Enum range ordering uses name order in SQL v1, whereas v2 index keys order by numeric value.
                if eff_op != BinOp::Eq && matches!(col_type, ColumnType::Enum(_)) {
                    continue;
                }
                let Ok(Some(key)) = norm_key(col_type, Some(&lit_text), idx.version) else {
                    continue;
                };

                let mut matched: Vec<usize> = Vec::new();
                if eff_op == BinOp::Eq {
                    if let Some(codes) = bucket.get(&key) {
                        for code in codes {
                            if let Some(i) = table.row_index_by_code(code) {
                                matched.push(i);
                            }
                        }
                    }
                    matched.sort_unstable();
                    consider(
                        &mut best,
                        IndexPlan {
                            prop: prop_name.clone(),
                            op_desc: "=",
                            indices: matched,
                        },
                    );
                } else {
                    for (k, codes) in bucket {
                        let ord = ordinal_cmp(k, &key);
                        let ok = match eff_op {
                            BinOp::Lt => ord == Ordering::Less,
                            BinOp::Le => ord != Ordering::Greater,
                            BinOp::Gt => ord == Ordering::Greater,
                            BinOp::Ge => ord != Ordering::Less,
                            _ => false,
                        };
                        if ok {
                            for code in codes {
                                if let Some(i) = table.row_index_by_code(code) {
                                    matched.push(i);
                                }
                            }
                        }
                    }
                    matched.sort_unstable();
                    matched.dedup();
                    consider(
                        &mut best,
                        IndexPlan {
                            prop: prop_name.clone(),
                            op_desc: "range",
                            indices: matched,
                        },
                    );
                }
            }
            Expr::Between {
                expr: target,
                low,
                high,
                negated: false,
            } => {
                let Some(col_name) = extract_col_name(target, alias) else {
                    continue;
                };
                let (Some(lo_txt), Some(hi_txt)) = (
                    extract_literal_or_param_text(ctx, low),
                    extract_literal_or_param_text(ctx, high),
                ) else {
                    continue;
                };
                let Some((prop_name, bucket)) = idx
                    .properties
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(col_name))
                else {
                    continue;
                };
                let Some(col_type) = manifest.get(prop_name) else {
                    continue;
                };
                if matches!(col_type, ColumnType::Enum(_)) {
                    continue;
                }
                let (Ok(Some(lo_k)), Ok(Some(hi_k))) = (
                    norm_key(col_type, Some(&lo_txt), idx.version),
                    norm_key(col_type, Some(&hi_txt), idx.version),
                ) else {
                    continue;
                };
                let mut matched = Vec::new();
                for (k, codes) in bucket {
                    if ordinal_cmp(k, &lo_k) != Ordering::Less
                        && ordinal_cmp(k, &hi_k) != Ordering::Greater
                    {
                        for code in codes {
                            if let Some(i) = table.row_index_by_code(code) {
                                matched.push(i);
                            }
                        }
                    }
                }
                matched.sort_unstable();
                matched.dedup();
                consider(
                    &mut best,
                    IndexPlan {
                        prop: prop_name.clone(),
                        op_desc: "between",
                        indices: matched,
                    },
                );
            }
            Expr::InList {
                expr: target,
                list,
                negated: false,
            } => {
                let Some(col_name) = extract_col_name(target, alias) else {
                    continue;
                };
                let Some((prop_name, bucket)) = idx
                    .properties
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(col_name))
                else {
                    continue;
                };
                let Some(col_type) = manifest.get(prop_name) else {
                    continue;
                };
                let mut matched = Vec::new();
                let mut all_const = true;
                for item in list {
                    let Some(lit) = extract_literal_or_param_text(ctx, item) else {
                        all_const = false;
                        break;
                    };
                    let Ok(Some(k)) = norm_key(col_type, Some(&lit), idx.version) else {
                        all_const = false;
                        break;
                    };
                    if let Some(codes) = bucket.get(&k) {
                        for code in codes {
                            if let Some(i) = table.row_index_by_code(code) {
                                matched.push(i);
                            }
                        }
                    }
                }
                if all_const {
                    matched.sort_unstable();
                    matched.dedup();
                    consider(
                        &mut best,
                        IndexPlan {
                            prop: prop_name.clone(),
                            op_desc: "IN",
                            indices: matched,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    best
}

fn flip_cmp_op(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        other => other,
    }
}

fn collect_and_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        op: BinOp::And,
        left,
        right,
    } = expr
    {
        collect_and_conjuncts(left, out);
        collect_and_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

fn extract_col_name<'a>(expr: &'a Expr, alias: &str) -> Option<&'a str> {
    if let Expr::Path(parts) = expr {
        if parts.len() == 1 {
            return Some(parts[0].as_str());
        }
        if parts.len() == 2 && parts[0].eq_ignore_ascii_case(alias) {
            return Some(parts[1].as_str());
        }
    }
    None
}

fn extract_literal_or_param_text(ctx: &EvalContext<'_>, expr: &Expr) -> Option<String> {
    match expr {
        Expr::Integer(s) | Expr::Decimal(s) | Expr::String(s) => Some(s.clone()),
        Expr::Unary { op: UnOp::Neg, expr } => match expr.as_ref() {
            Expr::Integer(s) | Expr::Decimal(s) => Some(format!("-{s}")),
            _ => None,
        },
        Expr::TypedLiteral {
            ty: SqlType::Uuid,
            text,
        } => Some(text.trim().to_ascii_lowercase()),
        Expr::Parameter { name, pos_index } => {
            let v = ctx.resolve_param(name, *pos_index).ok()?;
            match v {
                SqlValue::Integer(i) => Some(i.to_string()),
                SqlValue::Decimal(d) => Some(d.to_string()),
                SqlValue::Text(s) => Some(s),
                SqlValue::Uuid(u) => Some(u),
                _ => None,
            }
        }
        _ => None,
    }
}

fn find_table_binding(bindings: &[SourceBinding], qualifier: &str) -> Result<(usize, String), SqlError> {
    for (i, b) in bindings.iter().enumerate() {
        if b.alias().eq_ignore_ascii_case(qualifier) {
            if let SourceBinding::Table { table_name, .. } = b {
                return Ok((i, table_name.clone()));
            }
        }
    }
    Err(SqlError::unknown_table(qualifier))
}

fn lookup_alias_in_bindings<'db>(
    bindings: &[SourceBinding],
    row: &ScopeRow<'db>,
    qualifier: &str,
) -> Result<(String, Option<SourceRow<'db>>), SqlError> {
    for (i, b) in bindings.iter().enumerate() {
        if b.alias().eq_ignore_ascii_case(qualifier) {
            if let SourceBinding::Table { table_name, .. } = b {
                return Ok((table_name.clone(), Some(row.get(i).clone())));
            }
        }
    }
    Err(SqlError::unknown_table(qualifier))
}

fn expand_select_items(
    ctx: &EvalContext<'_>,
    items: &[SelectItem],
    bindings: &[SourceBinding],
) -> Result<Vec<(Expr, Option<String>)>, SqlError> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Expr { expr, alias } => out.push((expr.clone(), alias.clone())),
            SelectItem::Wildcard => {
                for b in bindings {
                    push_binding_columns(ctx, b, &mut out);
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let b = bindings
                    .iter()
                    .find(|b| b.alias().eq_ignore_ascii_case(qual))
                    .ok_or_else(|| SqlError::unknown_table(qual))?;
                push_binding_columns(ctx, b, &mut out);
            }
        }
    }
    Ok(out)
}

fn push_binding_columns(
    ctx: &EvalContext<'_>,
    b: &SourceBinding,
    out: &mut Vec<(Expr, Option<String>)>,
) {
    match b {
        SourceBinding::Table { alias, table_name } => {
            if let Some(ts) = ctx.schema.get(table_name) {
                for c in &ts.columns {
                    out.push((
                        Expr::Path(vec![alias.clone(), c.name.clone()]),
                        Some(c.name.clone()),
                    ));
                }
            }
        }
        SourceBinding::Derived { alias, columns } => {
            for c in columns {
                out.push((
                    Expr::Path(vec![alias.clone(), c.name.clone()]),
                    Some(c.name.clone()),
                ));
            }
        }
    }
}

fn is_agg_name(name: &str) -> bool {
    matches!(name, "COUNT" | "SUM" | "AVG" | "MIN" | "MAX")
}

fn contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Call { name, args, .. } => {
            is_agg_name(name) || args.iter().any(contains_aggregate)
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Cast { expr, .. } => contains_aggregate(expr),
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::Between {
            expr, low, high, ..
        } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::InSubquery { expr, .. } => contains_aggregate(expr),
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            contains_aggregate(expr)
                || contains_aggregate(pattern)
                || escape.as_deref().is_some_and(contains_aggregate)
        }
        Expr::AnyArray { left, array, .. } => contains_aggregate(left) || contains_aggregate(array),
        Expr::Subscript { target, key } => contains_aggregate(target) || contains_aggregate(key),
        Expr::Case {
            operand,
            whens,
            else_expr,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || whens
                    .iter()
                    .any(|(c, v)| contains_aggregate(c) || contains_aggregate(v))
                || else_expr.as_deref().is_some_and(contains_aggregate)
        }
        _ => false,
    }
}

fn exprs_same_path(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Path(pa), Expr::Path(pb)) => {
            if pa.len() == pb.len() {
                pa.iter()
                    .zip(pb.iter())
                    .all(|(x, y)| x.eq_ignore_ascii_case(y))
            } else if pa.len() == 1 && pb.len() == 2 {
                pa[0].eq_ignore_ascii_case(&pb[1])
            } else if pa.len() == 2 && pb.len() == 1 {
                pa[1].eq_ignore_ascii_case(&pb[0])
            } else {
                false
            }
        }
        _ => false,
    }
}

fn validate_grouped_expr(expr: &Expr, group_by: &[Expr]) -> Result<(), SqlError> {
    if group_by.iter().any(|g| exprs_same_path(expr, g)) {
        return Ok(());
    }
    match expr {
        Expr::Call { name, args, .. } => {
            if is_agg_name(name) {
                return Ok(());
            }
            for a in args {
                validate_grouped_expr(a, group_by)?;
            }
            Ok(())
        }
        Expr::Path(parts) => Err(SqlError::aggregate_err(format!(
            "column '{}' must appear in GROUP BY or an aggregate",
            parts.join(".")
        ))),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Cast { expr, .. } => validate_grouped_expr(expr, group_by),
        Expr::Binary { left, right, .. } => {
            validate_grouped_expr(left, group_by)?;
            validate_grouped_expr(right, group_by)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_grouped_expr(expr, group_by)?;
            validate_grouped_expr(low, group_by)?;
            validate_grouped_expr(high, group_by)
        }
        Expr::Subscript { target, key } => {
            validate_grouped_expr(target, group_by)?;
            validate_grouped_expr(key, group_by)
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_grouped_expr(op, group_by)?;
            }
            for (c, v) in whens {
                validate_grouped_expr(c, group_by)?;
                validate_grouped_expr(v, group_by)?;
            }
            if let Some(el) = else_expr {
                validate_grouped_expr(el, group_by)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Infers canonical column name and static `SqlType` of an expression, checking `XQ003`/`XQ004`/`XQ005`.
fn infer_expr_meta<'db>(
    ctx: &EvalContext<'db>,
    expr: &Expr,
    bindings: &[SourceBinding],
    outer: Option<&OuterScope<'_, 'db>>,
) -> Result<(String, SqlType), SqlError> {
    match expr {
        Expr::Null => Ok(("?column?".to_string(), SqlType::Null)),
        Expr::Bool(_) => Ok(("?column?".to_string(), SqlType::Boolean)),
        Expr::Integer(s) => {
            if s.parse::<i64>().is_ok() {
                Ok(("?column?".to_string(), SqlType::Integer))
            } else {
                Ok(("?column?".to_string(), SqlType::Decimal))
            }
        }
        Expr::Decimal(_) => Ok(("?column?".to_string(), SqlType::Decimal)),
        Expr::Double(_) => Ok(("?column?".to_string(), SqlType::Double)),
        Expr::String(_) => Ok(("?column?".to_string(), SqlType::Text)),
        Expr::TypedLiteral { ty, .. } => Ok(("?column?".to_string(), *ty)),
        Expr::Parameter { name, pos_index } => {
            let v = ctx.resolve_param(name, *pos_index)?;
            let label = name.clone().unwrap_or_else(|| format!("${}", pos_index + 1));
            Ok((label, v.sql_type()))
        }
        Expr::Path(parts) => infer_path_meta(ctx, parts, bindings, outer),
        Expr::Subscript { target, key } => {
            let (_, tt) = infer_expr_meta(ctx, target, bindings, outer)?;
            let (_, _kt) = infer_expr_meta(ctx, key, bindings, outer)?;
            if tt != SqlType::Map && tt != SqlType::Null {
                return Err(SqlError::type_err("subscript requires a MAP"));
            }
            Ok(("?column?".to_string(), SqlType::Text))
        }
        Expr::Unary { op, expr } => {
            let (_, t) = infer_expr_meta(ctx, expr, bindings, outer)?;
            match op {
                UnOp::Not => Ok(("?column?".to_string(), SqlType::Boolean)),
                UnOp::Neg | UnOp::Pos => {
                    if !t.is_numeric() && t != SqlType::Interval && t != SqlType::Null {
                        return Err(SqlError::type_err("unary +/- requires a number"));
                    }
                    Ok(("?column?".to_string(), t))
                }
            }
        }
        Expr::Binary { op, left, right } => {
            let (_, lt) = infer_expr_meta(ctx, left, bindings, outer)?;
            let (_, rt) = infer_expr_meta(ctx, right, bindings, outer)?;
            match op {
                BinOp::Or | BinOp::And => Ok(("?column?".to_string(), SqlType::Boolean)),
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                    if !types_comparable(lt, rt) {
                        return Err(SqlError::type_err(format!(
                            "cannot compare {} and {}",
                            lt.name(),
                            rt.name()
                        )));
                    }
                    Ok(("?column?".to_string(), SqlType::Boolean))
                }
                BinOp::Concat => Ok(("?column?".to_string(), SqlType::Text)),
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    let res_ty = infer_arith_type(lt, rt)?;
                    Ok(("?column?".to_string(), res_ty))
                }
            }
        }
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
            let _ = infer_expr_meta(ctx, expr, bindings, outer)?;
            Ok(("?column?".to_string(), SqlType::Boolean))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            let _ = infer_expr_meta(ctx, expr, bindings, outer)?;
            let _ = infer_expr_meta(ctx, low, bindings, outer)?;
            let _ = infer_expr_meta(ctx, high, bindings, outer)?;
            Ok(("?column?".to_string(), SqlType::Boolean))
        }
        Expr::InList { expr, list, .. } => {
            let _ = infer_expr_meta(ctx, expr, bindings, outer)?;
            for item in list {
                let _ = infer_expr_meta(ctx, item, bindings, outer)?;
            }
            Ok(("?column?".to_string(), SqlType::Boolean))
        }
        Expr::InSubquery { expr, .. } => {
            let _ = infer_expr_meta(ctx, expr, bindings, outer)?;
            Ok(("?column?".to_string(), SqlType::Boolean))
        }
        Expr::Exists { .. } => Ok(("?column?".to_string(), SqlType::Boolean)),
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            let _ = infer_expr_meta(ctx, expr, bindings, outer)?;
            let _ = infer_expr_meta(ctx, pattern, bindings, outer)?;
            if let Some(esc) = escape {
                let _ = infer_expr_meta(ctx, esc, bindings, outer)?;
            }
            Ok(("?column?".to_string(), SqlType::Boolean))
        }
        Expr::AnyArray { left, array, .. } => {
            let _ = infer_expr_meta(ctx, left, bindings, outer)?;
            let _ = infer_expr_meta(ctx, array, bindings, outer)?;
            Ok(("?column?".to_string(), SqlType::Boolean))
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
        } => {
            if let Some(op) = operand {
                let _ = infer_expr_meta(ctx, op, bindings, outer)?;
            }
            let mut ty = SqlType::Null;
            for (c, v) in whens {
                let _ = infer_expr_meta(ctx, c, bindings, outer)?;
                let (_, vt) = infer_expr_meta(ctx, v, bindings, outer)?;
                if ty == SqlType::Null {
                    ty = vt;
                }
            }
            if let Some(el) = else_expr {
                let (_, et) = infer_expr_meta(ctx, el, bindings, outer)?;
                if ty == SqlType::Null {
                    ty = et;
                }
            }
            Ok(("?column?".to_string(), ty))
        }
        Expr::Cast { expr, target } => {
            let _ = infer_expr_meta(ctx, expr, bindings, outer)?;
            Ok(("?column?".to_string(), *target))
        }
        Expr::Call {
            name, star, args, ..
        } => {
            let ty = match name.as_str() {
                "COUNT" => SqlType::Integer,
                "SUM" => {
                    let (_, at) = infer_expr_meta(ctx, &args[0], bindings, outer)?;
                    at
                }
                "AVG" => {
                    let (_, at) = infer_expr_meta(ctx, &args[0], bindings, outer)?;
                    if at == SqlType::Decimal {
                        SqlType::Decimal
                    } else {
                        SqlType::Double
                    }
                }
                "MIN" | "MAX" => infer_expr_meta(ctx, &args[0], bindings, outer)?.1,
                "LOWER" | "UPPER" | "TRIM" | "SUBSTRING" | "REPLACE" => SqlType::Text,
                "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "POSITION" | "CARDINALITY" => {
                    SqlType::Integer
                }
                "ABS" | "ROUND" | "FLOOR" | "CEIL" | "CEILING" => {
                    infer_expr_meta(ctx, &args[0], bindings, outer)?.1
                }
                "EXTRACT" => {
                    if let Some(Expr::String(part)) = args.first() {
                        if part.eq_ignore_ascii_case("SECOND") {
                            SqlType::Decimal
                        } else {
                            SqlType::Integer
                        }
                    } else {
                        SqlType::Integer
                    }
                }
                "DATE_TRUNC" => infer_expr_meta(ctx, &args[1], bindings, outer)?.1,
                "CURRENT_DATE" => SqlType::Date,
                "CURRENT_TIMESTAMP" => SqlType::Timestamptz,
                "VERIFY_HASH" => SqlType::Boolean,
                "COALESCE" => {
                    let mut t = SqlType::Null;
                    for a in args {
                        let (_, at) = infer_expr_meta(ctx, a, bindings, outer)?;
                        if t == SqlType::Null && at != SqlType::Null {
                            t = at;
                        }
                    }
                    t
                }
                "NULLIF" => infer_expr_meta(ctx, &args[0], bindings, outer)?.1,
                _ => {
                    let _ = star;
                    return Err(SqlError::syntax(format!("no function named {name}"), 0, 0));
                }
            };
            Ok((name.to_ascii_lowercase(), ty))
        }
        Expr::Subquery(sub) => {
            // Infer from first select item of subquery
            let dummy = eval_query(
                ctx,
                sub,
                outer,
            );
            match dummy {
                Ok(r) => {
                    let col = r.columns.first().ok_or_else(|| {
                        SqlError::syntax("subquery must select one column", 0, 0)
                    })?;
                    Ok((col.name.clone(), col.sql_type))
                }
                Err(_) => {
                    // Correlated subquery: infer from its select item type heuristically
                    match sub.items.first() {
                        Some(SelectItem::Expr {
                            expr: Expr::Call { name, .. },
                            ..
                        }) if name == "COUNT" => Ok(("count".to_string(), SqlType::Integer)),
                        _ => Ok(("?column?".to_string(), SqlType::Null)),
                    }
                }
            }
        }
    }
}

fn infer_arith_type(a: SqlType, b: SqlType) -> Result<SqlType, SqlError> {
    if a == SqlType::Null {
        return Ok(b);
    }
    if b == SqlType::Null {
        return Ok(a);
    }
    if !a.is_numeric() || !b.is_numeric() {
        return Err(SqlError::type_err(format!(
            "arithmetic not supported on {} and {}",
            a.name(),
            b.name()
        )));
    }
    if a == SqlType::Double || b == SqlType::Double {
        Ok(SqlType::Double)
    } else if a == SqlType::Decimal || b == SqlType::Decimal {
        Ok(SqlType::Decimal)
    } else {
        Ok(SqlType::Integer)
    }
}

fn infer_path_meta<'db>(
    ctx: &EvalContext<'db>,
    parts: &[String],
    bindings: &[SourceBinding],
    outer: Option<&OuterScope<'_, 'db>>,
) -> Result<(String, SqlType), SqlError> {
    if parts.len() == 1 {
        let name = &parts[0];
        let mut matches: Vec<(String, SqlType)> = Vec::new();
        for b in bindings {
            if let Some(found) = lookup_binding_col_meta(ctx, b, name) {
                matches.push(found);
            }
        }
        if matches.len() == 1 {
            return Ok(matches.remove(0));
        }
        if matches.len() > 1 {
            return Err(SqlError::ambiguous(format!("ambiguous column '{name}'")));
        }
        if let Some(o) = outer {
            for b in o.bindings {
                if let Some(found) = lookup_binding_col_meta(ctx, b, name) {
                    return Ok(found);
                }
            }
        }
        return Err(SqlError::unknown_column(name));
    }

    // Qualified path: parts[0] is alias, parts[1..] are steps (to-one refs + final column)
    let qual = &parts[0];
    let binding = bindings
        .iter()
        .find(|b| b.alias().eq_ignore_ascii_case(qual))
        .or_else(|| {
            outer.and_then(|o| {
                o.bindings
                    .iter()
                    .find(|b| b.alias().eq_ignore_ascii_case(qual))
            })
        })
        .ok_or_else(|| SqlError::unknown_column(&parts.join(".")))?;

    match binding {
        SourceBinding::Derived { columns, .. } => {
            if parts.len() != 2 {
                return Err(SqlError::unknown_column(&parts.join(".")));
            }
            let c = columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&parts[1]))
                .ok_or_else(|| SqlError::unknown_column(&parts.join(".")))?;
            Ok((c.name.clone(), c.sql_type))
        }
        SourceBinding::Table { table_name, .. } => {
            let mut cur_table = table_name.clone();
            for step in &parts[1..parts.len() - 1] {
                cur_table = ctx
                    .relation_target_table(&cur_table, step)
                    .ok_or_else(|| SqlError::unknown_column(&parts.join(".")))?;
            }
            let leaf = parts.last().unwrap();
            if let Some(cs) = ctx.column_schema(&cur_table, leaf) {
                return Ok((cs.name.clone(), cs.sql_type));
            }
            if ctx.table_has_member(&cur_table, leaf) {
                return Ok((leaf.clone(), SqlType::Text));
            }
            Err(SqlError::unknown_column(&parts.join(".")))
        }
    }
}

fn lookup_binding_col_meta(
    ctx: &EvalContext<'_>,
    b: &SourceBinding,
    col: &str,
) -> Option<(String, SqlType)> {
    match b {
        SourceBinding::Table { table_name, .. } => {
            if let Some(cs) = ctx.column_schema(table_name, col) {
                return Some((cs.name.clone(), cs.sql_type));
            }
            if ctx.table_has_member(table_name, col) {
                return Some((col.to_string(), SqlType::Text));
            }
            None
        }
        SourceBinding::Derived { columns, .. } => columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col))
            .map(|c| (c.name.clone(), c.sql_type)),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_order_expr<'db>(
    ctx: &EvalContext<'db>,
    expr: &Expr,
    columns: &[SqlColumn],
    projected: &[SqlValue],
    bindings: &[SourceBinding],
    row: &ScopeRow<'db>,
    outer: Option<&OuterScope<'_, 'db>>,
    group: Option<&[ScopeRow<'db>]>,
) -> Result<SqlValue, SqlError> {
    if let Expr::Path(parts) = expr {
        if parts.len() == 1 {
            if let Some(idx) = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&parts[0]))
            {
                return Ok(projected[idx].clone());
            }
        }
    }
    eval_expr(ctx, expr, bindings, row, outer, group)
}

fn eval_predicate<'db>(
    ctx: &EvalContext<'db>,
    expr: &Expr,
    bindings: &[SourceBinding],
    row: &ScopeRow<'db>,
    outer: Option<&OuterScope<'_, 'db>>,
) -> Result<bool, SqlError> {
    Ok(matches!(
        eval_expr(ctx, expr, bindings, row, outer, None)?,
        SqlValue::Bool(true)
    ))
}

fn eval_expr<'db>(
    ctx: &EvalContext<'db>,
    expr: &Expr,
    bindings: &[SourceBinding],
    row: &ScopeRow<'db>,
    outer: Option<&OuterScope<'_, 'db>>,
    group: Option<&[ScopeRow<'db>]>,
) -> Result<SqlValue, SqlError> {
    match expr {
        Expr::Null => Ok(SqlValue::Null),
        Expr::Bool(b) => Ok(SqlValue::Bool(*b)),
        Expr::Integer(s) => {
            if let Ok(i) = s.parse::<i64>() {
                Ok(SqlValue::Integer(i))
            } else {
                s.parse::<Decimal>()
                    .map(SqlValue::Decimal)
                    .map_err(|_| SqlError::overflow(format!("integer literal overflow: {s}")))
            }
        }
        Expr::Decimal(s) => s
            .parse::<Decimal>()
            .map(SqlValue::Decimal)
            .map_err(|_| SqlError::type_err(format!("invalid decimal literal: {s}"))),
        Expr::Double(s) => s
            .parse::<f64>()
            .map(SqlValue::Double)
            .map_err(|_| SqlError::type_err(format!("invalid double literal: {s}"))),
        Expr::String(s) => Ok(SqlValue::Text(s.clone())),
        Expr::TypedLiteral { ty, text } => match ty {
            SqlType::Date => SqlDate::parse(text)
                .map(SqlValue::Date)
                .ok_or_else(|| SqlError::type_err(format!("invalid DATE literal '{text}'"))),
            SqlType::Time => SqlTime::parse(text)
                .map(SqlValue::Time)
                .ok_or_else(|| SqlError::type_err(format!("invalid TIME literal '{text}'"))),
            SqlType::Timestamp => SqlTimestamp::parse(text)
                .map(SqlValue::Timestamp)
                .ok_or_else(|| SqlError::type_err(format!("invalid TIMESTAMP literal '{text}'"))),
            SqlType::Timestamptz => SqlTimestampTz::parse(text)
                .map(SqlValue::Timestamptz)
                .ok_or_else(|| SqlError::type_err(format!("invalid TIMESTAMPTZ literal '{text}'"))),
            SqlType::Interval => SqlInterval::parse(text)
                .map(SqlValue::Interval)
                .ok_or_else(|| SqlError::type_err(format!("invalid INTERVAL literal '{text}'"))),
            SqlType::Uuid => Ok(SqlValue::Uuid(text.trim().to_ascii_lowercase())),
            _ => Err(SqlError::type_err("unsupported typed literal")),
        },
        Expr::Parameter { name, pos_index } => ctx.resolve_param(name, *pos_index),
        Expr::Path(parts) => eval_path(ctx, parts, bindings, row, outer),
        Expr::Subscript { target, key } => {
            let tv = eval_expr(ctx, target, bindings, row, outer, group)?;
            let kv = eval_expr(ctx, key, bindings, row, outer, group)?;
            match (tv, kv) {
                (SqlValue::Null, _) | (_, SqlValue::Null) => Ok(SqlValue::Null),
                (SqlValue::Map(m), SqlValue::Text(k)) => match m.get(&k) {
                    Some(Some(v)) => Ok(SqlValue::Text(v.clone())),
                    _ => Ok(SqlValue::Null),
                },
                _ => Err(SqlError::type_err("subscript requires MAP and TEXT key")),
            }
        }
        Expr::Unary { op, expr } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            match op {
                UnOp::Not => match v {
                    SqlValue::Null => Ok(SqlValue::Null),
                    SqlValue::Bool(b) => Ok(SqlValue::Bool(!b)),
                    _ => Err(SqlError::type_err("NOT requires BOOLEAN")),
                },
                UnOp::Pos => Ok(v),
                UnOp::Neg => match v {
                    SqlValue::Null => Ok(SqlValue::Null),
                    SqlValue::Integer(i) => i
                        .checked_neg()
                        .map(SqlValue::Integer)
                        .ok_or_else(|| SqlError::overflow("integer negation overflow")),
                    SqlValue::Decimal(d) => Ok(SqlValue::Decimal(-d)),
                    SqlValue::Double(d) => Ok(SqlValue::Double(-d)),
                    SqlValue::Interval(i) => i
                        .0
                        .checked_neg()
                        .map(|t| SqlValue::Interval(SqlInterval(t)))
                        .ok_or_else(|| SqlError::overflow("interval negation overflow")),
                    _ => Err(SqlError::type_err("unary minus requires a number")),
                },
            }
        }
        Expr::Binary { op, left, right } => match op {
            BinOp::And => {
                let lv = eval_expr(ctx, left, bindings, row, outer, group)?;
                let rv = eval_expr(ctx, right, bindings, row, outer, group)?;
                match (lv, rv) {
                    (SqlValue::Bool(false), _) | (_, SqlValue::Bool(false)) => {
                        Ok(SqlValue::Bool(false))
                    }
                    (SqlValue::Bool(true), SqlValue::Bool(true)) => Ok(SqlValue::Bool(true)),
                    (SqlValue::Null, _) | (_, SqlValue::Null) => Ok(SqlValue::Null),
                    _ => Err(SqlError::type_err("AND requires BOOLEAN operands")),
                }
            }
            BinOp::Or => {
                let lv = eval_expr(ctx, left, bindings, row, outer, group)?;
                let rv = eval_expr(ctx, right, bindings, row, outer, group)?;
                match (lv, rv) {
                    (SqlValue::Bool(true), _) | (_, SqlValue::Bool(true)) => {
                        Ok(SqlValue::Bool(true))
                    }
                    (SqlValue::Bool(false), SqlValue::Bool(false)) => Ok(SqlValue::Bool(false)),
                    (SqlValue::Null, _) | (_, SqlValue::Null) => Ok(SqlValue::Null),
                    _ => Err(SqlError::type_err("OR requires BOOLEAN operands")),
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let lv = eval_expr(ctx, left, bindings, row, outer, group)?;
                let rv = eval_expr(ctx, right, bindings, row, outer, group)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(SqlValue::Null);
                }
                let ord = compare_values(&lv, &rv).ok_or_else(|| {
                    SqlError::type_err(format!(
                        "cannot compare {} and {}",
                        lv.sql_type().name(),
                        rv.sql_type().name()
                    ))
                })?;
                let res = match op {
                    BinOp::Eq => ord == Ordering::Equal,
                    BinOp::Ne => ord != Ordering::Equal,
                    BinOp::Lt => ord == Ordering::Less,
                    BinOp::Le => ord != Ordering::Greater,
                    BinOp::Gt => ord == Ordering::Greater,
                    BinOp::Ge => ord != Ordering::Less,
                    _ => unreachable!(),
                };
                Ok(SqlValue::Bool(res))
            }
            BinOp::Concat => {
                let lv = eval_expr(ctx, left, bindings, row, outer, group)?;
                let rv = eval_expr(ctx, right, bindings, row, outer, group)?;
                match (lv, rv) {
                    (SqlValue::Null, _) | (_, SqlValue::Null) => Ok(SqlValue::Null),
                    (SqlValue::Text(a), SqlValue::Text(b)) => Ok(SqlValue::Text(format!("{a}{b}"))),
                    _ => Err(SqlError::type_err("'||' requires TEXT operands")),
                }
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                let lv = eval_expr(ctx, left, bindings, row, outer, group)?;
                let rv = eval_expr(ctx, right, bindings, row, outer, group)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(SqlValue::Null);
                }
                eval_arith(*op, lv, rv)
            }
        },
        Expr::IsNull { expr, negated } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            Ok(SqlValue::Bool(if *negated { !v.is_null() } else { v.is_null() }))
        }
        Expr::IsBool {
            expr,
            expected,
            negated,
        } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            let matched = matches!(v, SqlValue::Bool(b) if b == *expected);
            Ok(SqlValue::Bool(if *negated { !matched } else { matched }))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            let lo = eval_expr(ctx, low, bindings, row, outer, group)?;
            let hi = eval_expr(ctx, high, bindings, row, outer, group)?;
            if v.is_null() || lo.is_null() || hi.is_null() {
                return Ok(SqlValue::Null);
            }
            let ge = compare_values(&v, &lo).ok_or_else(|| SqlError::type_err("incomparable BETWEEN"))?
                != Ordering::Less;
            let le = compare_values(&v, &hi).ok_or_else(|| SqlError::type_err("incomparable BETWEEN"))?
                != Ordering::Greater;
            let inside = ge && le;
            Ok(SqlValue::Bool(if *negated { !inside } else { inside }))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            let mut saw_null = false;
            for item in list {
                let iv = eval_expr(ctx, item, bindings, row, outer, group)?;
                if iv.is_null() {
                    saw_null = true;
                } else if compare_values(&v, &iv) == Some(Ordering::Equal) {
                    return Ok(SqlValue::Bool(!negated));
                }
            }
            if saw_null {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Bool(*negated))
            }
        }
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            let sub_outer = OuterScope { bindings, row };
            let sub_res = eval_query(ctx, subquery, Some(&sub_outer))?;
            let mut saw_null = false;
            for sr in &sub_res.rows {
                let iv = sr.first().cloned().unwrap_or(SqlValue::Null);
                if iv.is_null() {
                    saw_null = true;
                } else if compare_values(&v, &iv) == Some(Ordering::Equal) {
                    return Ok(SqlValue::Bool(!negated));
                }
            }
            if saw_null {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Bool(*negated))
            }
        }
        Expr::Exists { subquery, negated } => {
            let sub_outer = OuterScope { bindings, row };
            let sub_res = eval_query(ctx, subquery, Some(&sub_outer))?;
            let exists = !sub_res.rows.is_empty();
            Ok(SqlValue::Bool(if *negated { !exists } else { exists }))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            case_insensitive,
            negated,
        } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            let p = eval_expr(ctx, pattern, bindings, row, outer, group)?;
            let esc = match escape {
                Some(e) => match eval_expr(ctx, e, bindings, row, outer, group)? {
                    SqlValue::Null => return Ok(SqlValue::Null),
                    SqlValue::Text(s) => s.chars().next(),
                    _ => return Err(SqlError::type_err("ESCAPE must be TEXT")),
                },
                None => None,
            };
            match (v, p) {
                (SqlValue::Null, _) | (_, SqlValue::Null) => Ok(SqlValue::Null),
                (SqlValue::Text(t), SqlValue::Text(pat)) => {
                    let m = eval_like(&t, &pat, esc, *case_insensitive);
                    Ok(SqlValue::Bool(if *negated { !m } else { m }))
                }
                _ => Err(SqlError::type_err("LIKE requires TEXT operands")),
            }
        }
        Expr::AnyArray { op, left, array } => {
            let lv = eval_expr(ctx, left, bindings, row, outer, group)?;
            let av = eval_expr(ctx, array, bindings, row, outer, group)?;
            match av {
                SqlValue::Null => Ok(SqlValue::Null),
                SqlValue::Array(items) => {
                    if lv.is_null() {
                        return Ok(SqlValue::Null);
                    }
                    let mut saw_null = false;
                    for item in items {
                        let Some(s) = item else {
                            saw_null = true;
                            continue;
                        };
                        let iv = SqlValue::Text(s);
                        if let Some(ord) = compare_values(&lv, &iv) {
                            let ok = match op {
                                BinOp::Eq => ord == Ordering::Equal,
                                BinOp::Ne => ord != Ordering::Equal,
                                BinOp::Lt => ord == Ordering::Less,
                                BinOp::Le => ord != Ordering::Greater,
                                BinOp::Gt => ord == Ordering::Greater,
                                BinOp::Ge => ord != Ordering::Less,
                                _ => false,
                            };
                            if ok {
                                return Ok(SqlValue::Bool(true));
                            }
                        }
                    }
                    if saw_null {
                        Ok(SqlValue::Null)
                    } else {
                        Ok(SqlValue::Bool(false))
                    }
                }
                _ => Err(SqlError::type_err("ANY() requires an ARRAY")),
            }
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let op_val = eval_expr(ctx, op_expr, bindings, row, outer, group)?;
                for (w, t) in whens {
                    let wv = eval_expr(ctx, w, bindings, row, outer, group)?;
                    if !op_val.is_null()
                        && !wv.is_null()
                        && compare_values(&op_val, &wv) == Some(Ordering::Equal)
                    {
                        return eval_expr(ctx, t, bindings, row, outer, group);
                    }
                }
            } else {
                for (w, t) in whens {
                    let wv = eval_expr(ctx, w, bindings, row, outer, group)?;
                    if matches!(wv, SqlValue::Bool(true)) {
                        return eval_expr(ctx, t, bindings, row, outer, group);
                    }
                }
            }
            match else_expr {
                Some(el) => eval_expr(ctx, el, bindings, row, outer, group),
                None => Ok(SqlValue::Null),
            }
        }
        Expr::Cast { expr, target } => {
            let v = eval_expr(ctx, expr, bindings, row, outer, group)?;
            eval_cast(v, *target)
        }
        Expr::Call {
            name,
            distinct,
            star,
            args,
        } => {
            if is_agg_name(name) {
                let grp = group.ok_or_else(|| {
                    SqlError::aggregate_err(format!("{name} used outside aggregate context"))
                })?;
                return eval_aggregate(ctx, name, *distinct, *star, args, bindings, outer, grp);
            }
            let mut evaled = Vec::with_capacity(args.len());
            for a in args {
                evaled.push(eval_expr(ctx, a, bindings, row, outer, group)?);
            }
            eval_scalar_function(name, evaled, ctx.now_utc)
        }
        Expr::Subquery(sub) => {
            let sub_outer = OuterScope { bindings, row };
            let sub_res = eval_query(ctx, sub, Some(&sub_outer))?;
            if sub_res.rows.is_empty() {
                return Ok(SqlValue::Null);
            }
            if sub_res.rows.len() > 1 {
                return Err(SqlError::cardinality(
                    "scalar subquery returned more than one row",
                ));
            }
            Ok(sub_res.rows[0].first().cloned().unwrap_or(SqlValue::Null))
        }
    }
}

fn eval_path<'db>(
    ctx: &EvalContext<'db>,
    parts: &[String],
    bindings: &[SourceBinding],
    row: &ScopeRow<'db>,
    outer: Option<&OuterScope<'_, 'db>>,
) -> Result<SqlValue, SqlError> {
    if parts.len() == 1 {
        let col = &parts[0];
        for (i, b) in bindings.iter().enumerate() {
            if lookup_binding_col_meta(ctx, b, col).is_some() {
                return read_source_col(ctx, b, row.get(i), col);
            }
        }
        if let Some(o) = outer {
            for (i, b) in o.bindings.iter().enumerate() {
                if lookup_binding_col_meta(ctx, b, col).is_some() {
                    return read_source_col(ctx, b, o.row.get(i), col);
                }
            }
        }
        return Err(SqlError::unknown_column(col));
    }

    let qual = &parts[0];
    let (binding, source_row) = bindings
        .iter()
        .enumerate()
        .find(|(_, b)| b.alias().eq_ignore_ascii_case(qual))
        .map(|(i, b)| (b, row.get(i)))
        .or_else(|| {
            outer.and_then(|o| {
                o.bindings
                    .iter()
                    .enumerate()
                    .find(|(_, b)| b.alias().eq_ignore_ascii_case(qual))
                    .map(|(i, b)| (b, o.row.get(i)))
            })
        })
        .ok_or_else(|| SqlError::unknown_column(&parts.join(".")))?;

    match (binding, source_row) {
        (_, SourceRow::NullRow) => Ok(SqlValue::Null),
        (SourceBinding::Derived { columns, .. }, SourceRow::DerivedRow(vals)) => {
            let idx = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&parts[1]))
                .ok_or_else(|| SqlError::unknown_column(&parts.join(".")))?;
            Ok(vals[idx].clone())
        }
        (SourceBinding::Table { .. }, SourceRow::TableRow { table_name, row_idx }) => {
            let mut cur_table = *table_name;
            let mut cur_idx = *row_idx;
            for step in &parts[1..parts.len() - 1] {
                let r = &ctx.db.tables[cur_table].rows[cur_idx];
                match r
                    .fields
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(step))
                    .map(|(_, v)| v)
                {
                    Some(FieldValue::SingleRef { target, .. }) => {
                        cur_table = target.table.as_str();
                        cur_idx = target.row_index;
                    }
                    Some(FieldValue::Null) | None => return Ok(SqlValue::Null),
                    _ => return Err(SqlError::unknown_column(&parts.join("."))),
                }
            }
            let leaf = parts.last().unwrap();
            let r = &ctx.db.tables[cur_table].rows[cur_idx];
            Ok(ctx.read_row_column(cur_table, r, leaf))
        }
        _ => Ok(SqlValue::Null),
    }
}

fn read_source_col<'db>(
    ctx: &EvalContext<'db>,
    binding: &SourceBinding,
    source_row: &SourceRow<'db>,
    col: &str,
) -> Result<SqlValue, SqlError> {
    match (binding, source_row) {
        (_, SourceRow::NullRow) => Ok(SqlValue::Null),
        (SourceBinding::Table { .. }, SourceRow::TableRow { table_name, row_idx }) => {
            let r = &ctx.db.tables[*table_name].rows[*row_idx];
            Ok(ctx.read_row_column(table_name, r, col))
        }
        (SourceBinding::Derived { columns, .. }, SourceRow::DerivedRow(vals)) => {
            let idx = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(col))
                .ok_or_else(|| SqlError::unknown_column(col))?;
            Ok(vals[idx].clone())
        }
        _ => Ok(SqlValue::Null),
    }
}

fn eval_arith(op: BinOp, lv: SqlValue, rv: SqlValue) -> Result<SqlValue, SqlError> {
    match (lv, rv) {
        (SqlValue::Integer(a), SqlValue::Integer(b)) => {
            let res = match op {
                BinOp::Add => a.checked_add(b),
                BinOp::Sub => a.checked_sub(b),
                BinOp::Mul => a.checked_mul(b),
                BinOp::Div => {
                    if b == 0 {
                        return Err(SqlError::div_zero());
                    }
                    a.checked_div(b)
                }
                BinOp::Mod => {
                    if b == 0 {
                        return Err(SqlError::div_zero());
                    }
                    a.checked_rem(b)
                }
                _ => unreachable!(),
            };
            res.map(SqlValue::Integer)
                .ok_or_else(|| SqlError::overflow("INTEGER arithmetic overflow"))
        }
        (SqlValue::Decimal(a), SqlValue::Decimal(b)) => eval_decimal_arith(op, a, b),
        (SqlValue::Integer(a), SqlValue::Decimal(b)) => eval_decimal_arith(op, Decimal::from(a), b),
        (SqlValue::Decimal(a), SqlValue::Integer(b)) => eval_decimal_arith(op, a, Decimal::from(b)),
        (SqlValue::Double(a), SqlValue::Double(b)) => Ok(SqlValue::Double(eval_f64_arith(op, a, b))),
        (SqlValue::Integer(a), SqlValue::Double(b)) => {
            Ok(SqlValue::Double(eval_f64_arith(op, a as f64, b)))
        }
        (SqlValue::Double(a), SqlValue::Integer(b)) => {
            Ok(SqlValue::Double(eval_f64_arith(op, a, b as f64)))
        }
        (SqlValue::Decimal(a), SqlValue::Double(b)) => {
            Ok(SqlValue::Double(eval_f64_arith(op, a.to_f64().unwrap_or(f64::NAN), b)))
        }
        (SqlValue::Double(a), SqlValue::Decimal(b)) => {
            Ok(SqlValue::Double(eval_f64_arith(op, a, b.to_f64().unwrap_or(f64::NAN))))
        }
        (a, b) => Err(SqlError::type_err(format!(
            "cannot apply arithmetic to {} and {}",
            a.sql_type().name(),
            b.sql_type().name()
        ))),
    }
}

fn eval_decimal_arith(op: BinOp, a: Decimal, b: Decimal) -> Result<SqlValue, SqlError> {
    let res = match op {
        BinOp::Add => a.checked_add(b),
        BinOp::Sub => a.checked_sub(b),
        BinOp::Mul => a.checked_mul(b),
        BinOp::Div => {
            if b.is_zero() {
                return Err(SqlError::div_zero());
            }
            a.checked_div(b).map(|d| d.normalize())
        }
        BinOp::Mod => {
            if b.is_zero() {
                return Err(SqlError::div_zero());
            }
            a.checked_rem(b)
        }
        _ => unreachable!(),
    };
    res.map(SqlValue::Decimal)
        .ok_or_else(|| SqlError::overflow("DECIMAL arithmetic overflow"))
}

fn eval_f64_arith(op: BinOp, a: f64, b: f64) -> f64 {
    match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => a / b,
        BinOp::Mod => a % b,
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_aggregate<'db>(
    ctx: &EvalContext<'db>,
    name: &str,
    distinct: bool,
    star: bool,
    args: &[Expr],
    bindings: &[SourceBinding],
    outer: Option<&OuterScope<'_, 'db>>,
    group: &[ScopeRow<'db>],
) -> Result<SqlValue, SqlError> {
    if name == "COUNT" && star {
        return Ok(SqlValue::Integer(group.len() as i64));
    }
    let arg_expr = args
        .first()
        .ok_or_else(|| SqlError::syntax(format!("{name} requires an argument"), 0, 0))?;

    let mut vals = Vec::new();
    let mut seen = HashSet::new();
    for r in group {
        let v = eval_expr(ctx, arg_expr, bindings, r, outer, None)?;
        if v.is_null() {
            continue;
        }
        if distinct && !seen.insert(group_key(&v)) {
            continue;
        }
        vals.push(v);
    }

    match name {
        "COUNT" => Ok(SqlValue::Integer(vals.len() as i64)),
        "SUM" => {
            if vals.is_empty() {
                return Ok(SqlValue::Null);
            }
            match vals[0] {
                SqlValue::Integer(_) => {
                    let mut sum: i64 = 0;
                    for v in vals {
                        let SqlValue::Integer(i) = v else {
                            return Err(SqlError::type_err("mixed types in SUM"));
                        };
                        sum = sum
                            .checked_add(i)
                            .ok_or_else(|| SqlError::overflow("SUM(INTEGER) overflow"))?;
                    }
                    Ok(SqlValue::Integer(sum))
                }
                SqlValue::Decimal(_) => {
                    let mut sum = Decimal::ZERO;
                    for v in vals {
                        let SqlValue::Decimal(d) = v else {
                            return Err(SqlError::type_err("mixed types in SUM"));
                        };
                        sum = sum
                            .checked_add(d)
                            .ok_or_else(|| SqlError::overflow("SUM(DECIMAL) overflow"))?;
                    }
                    Ok(SqlValue::Decimal(sum))
                }
                SqlValue::Double(_) => {
                    let mut sum = 0.0f64;
                    for v in vals {
                        let SqlValue::Double(d) = v else {
                            return Err(SqlError::type_err("mixed types in SUM"));
                        };
                        sum += d;
                    }
                    Ok(SqlValue::Double(sum))
                }
                _ => Err(SqlError::type_err("SUM requires numeric values")),
            }
        }
        "AVG" => {
            if vals.is_empty() {
                return Ok(SqlValue::Null);
            }
            let count = vals.len();
            match vals[0] {
                SqlValue::Integer(_) => {
                    let mut sum: i128 = 0;
                    for v in vals {
                        let SqlValue::Integer(i) = v else {
                            return Err(SqlError::type_err("mixed types in AVG"));
                        };
                        sum += i as i128;
                    }
                    Ok(SqlValue::Double(sum as f64 / count as f64))
                }
                SqlValue::Decimal(_) => {
                    let mut sum = Decimal::ZERO;
                    for v in vals {
                        let SqlValue::Decimal(d) = v else {
                            return Err(SqlError::type_err("mixed types in AVG"));
                        };
                        sum = sum
                            .checked_add(d)
                            .ok_or_else(|| SqlError::overflow("AVG(DECIMAL) overflow"))?;
                    }
                    let avg = sum
                        .checked_div(Decimal::from(count as i64))
                        .ok_or_else(SqlError::div_zero)?;
                    Ok(SqlValue::Decimal(avg.normalize()))
                }
                SqlValue::Double(_) => {
                    let mut sum = 0.0f64;
                    for v in vals {
                        let SqlValue::Double(d) = v else {
                            return Err(SqlError::type_err("mixed types in AVG"));
                        };
                        sum += d;
                    }
                    Ok(SqlValue::Double(sum / count as f64))
                }
                _ => Err(SqlError::type_err("AVG requires numeric values")),
            }
        }
        "MIN" => {
            let mut best: Option<SqlValue> = None;
            for v in vals {
                if best
                    .as_ref()
                    .map_or(true, |b| compare_values(&v, b) == Some(Ordering::Less))
                {
                    best = Some(v);
                }
            }
            Ok(best.unwrap_or(SqlValue::Null))
        }
        "MAX" => {
            let mut best: Option<SqlValue> = None;
            for v in vals {
                if best
                    .as_ref()
                    .map_or(true, |b| compare_values(&v, b) == Some(Ordering::Greater))
                {
                    best = Some(v);
                }
            }
            Ok(best.unwrap_or(SqlValue::Null))
        }
        _ => Err(SqlError::syntax(format!("unknown aggregate {name}"), 0, 0)),
    }
}
