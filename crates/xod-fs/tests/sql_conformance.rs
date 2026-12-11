use std::fs;
use std::path::PathBuf;

use serde_json::Value;
use xod_core::sql::types::{DatabaseSqlSchema, SqlColumnSchema, SqlType, TableSqlSchema};
use xod_core::{Database, OpenOptions};
use xod_fs::open_dir;

fn xod2_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("xod2")
}

/// Schema for the committed 2.0.1 conformance dataset (`conformance/Xod.Conformance/Model.cs`),
/// which predates `<Schema>` manifests in `.xtab`.
fn dataset_schema() -> DatabaseSqlSchema {
    let col = |name: &str, sql_type: SqlType| SqlColumnSchema {
        name: name.to_string(),
        sql_type,
        is_float32: false,
        crypto: None,
    };
    let f32_col = |name: &str| SqlColumnSchema {
        name: name.to_string(),
        sql_type: SqlType::Double,
        is_float32: true,
        crypto: None,
    };

    let mut s = DatabaseSqlSchema::new();
    s.insert(
        "Xod.Conformance.Model.Address".to_string(),
        TableSqlSchema {
            columns: vec![col("City", SqlType::Text), col("Country", SqlType::Text)],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Customer".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("Name", SqlType::Text),
                col("Email", SqlType::Text),
                col("Tier", SqlType::Text),
                col("City", SqlType::Text),
                col("Rating", SqlType::Integer),
                col("CreditLimit", SqlType::Decimal),
                col("Joined", SqlType::Timestamp),
                col("Active", SqlType::Boolean),
                col("PasswordHash", SqlType::Text),
                col("Tags", SqlType::Map),
                col("Labels", SqlType::Array),
            ],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Order".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("CustomerId", SqlType::Integer),
                col("Status", SqlType::Text),
                col("Placed", SqlType::Date),
                col("Discount", SqlType::Decimal),
            ],
        },
    );
    s.insert(
        "Xod.Conformance.Model.OrderLine".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("OrderId", SqlType::Integer),
                col("ProductId", SqlType::Integer),
                col("Quantity", SqlType::Integer),
                col("UnitPrice", SqlType::Decimal),
            ],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Product".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("Sku", SqlType::Text),
                col("Name", SqlType::Text),
                col("Category", SqlType::Text),
                col("Price", SqlType::Decimal),
                col("Weight", SqlType::Double),
                col("Discontinued", SqlType::Boolean),
            ],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Event".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("Title", SqlType::Text),
                col("Priority", SqlType::Integer),
                col("Seats", SqlType::Integer),
                col("Big", SqlType::Integer),
                col("Huge", SqlType::Decimal),
                f32_col("Ratio"),
                col("Score", SqlType::Double),
                col("Price", SqlType::Decimal),
                col("Code", SqlType::Text),
                col("Perms", SqlType::Text),
                col("Ref", SqlType::Uuid),
                col("StartsUtc", SqlType::Timestamp),
                col("Floating", SqlType::Timestamp),
                col("At", SqlType::Timestamptz),
                col("Day", SqlType::Date),
                col("Opens", SqlType::Time),
                col("Length", SqlType::Interval),
                col("MaybeInt", SqlType::Integer),
                col("MaybeWhen", SqlType::Timestamp),
                col("MaybeFlag", SqlType::Boolean),
                col("Html", SqlType::Text),
                col("Fee", SqlType::Decimal),
            ],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Integration".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("Name", SqlType::Text),
                col("ApiKey", SqlType::Text),
            ],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Shop.Note".to_string(),
        TableSqlSchema {
            columns: vec![col("Id", SqlType::Integer), col("Text", SqlType::Text)],
        },
    );
    s.insert(
        "Xod.Conformance.Model.Archive.Note".to_string(),
        TableSqlSchema {
            columns: vec![
                col("Id", SqlType::Integer),
                col("Text", SqlType::Text),
                col("Year", SqlType::Integer),
            ],
        },
    );
    s
}

fn json_cell_eq(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Number(a), Value::Number(b)) => {
            if a == b {
                return true;
            }
            match (a.as_f64(), b.as_f64()) {
                (Some(fa), Some(fb)) => (fa - fb).abs() <= 1e-12 * fa.abs().max(fb.abs()).max(1.0),
                _ => false,
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| json_cell_eq(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|bv| json_cell_eq(v, bv)))
        }
        _ => got == want,
    }
}

fn run_all_cases_on(fixture_name: &str, db: &Database, db_locked: Option<&Database>) {
    let schema = dataset_schema();
    let cases_dir = xod2_root().join("conformance/cases");
    let mut files: Vec<PathBuf> = fs::read_dir(&cases_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();

    let mut total = 0usize;
    let mut failures: Vec<String> = Vec::new();

    for path in files {
        let raw = fs::read_to_string(&path).unwrap();
        let suite: Value = serde_json::from_str(&raw).unwrap();
        let cases = suite["cases"].as_array().unwrap();
        for case in cases {
            let id = case["id"].as_str().unwrap();
            let sql = case["sql"].as_str().unwrap();
            let requires = case.get("requires").and_then(Value::as_str);

            let target_db = match requires {
                Some("password") => {
                    if fixture_name != "password" {
                        continue;
                    }
                    db
                }
                Some("no-password") => {
                    let Some(locked) = db_locked else {
                        continue;
                    };
                    locked
                }
                _ => db,
            };

            total += 1;

            if let Some(want_err) = case.get("error").and_then(Value::as_str) {
                match target_db.query(sql, Some(&schema)) {
                    Ok(_) => failures.push(format!(
                        "[{fixture_name}/{id}] expected error {want_err}, got Ok"
                    )),
                    Err(e) => {
                        if e.code != want_err {
                            failures.push(format!(
                                "[{fixture_name}/{id}] expected error {want_err}, got {} ({})",
                                e.code, e.message
                            ));
                        }
                    }
                }
                continue;
            }

            let res = match target_db.query(sql, Some(&schema)) {
                Ok(r) => r,
                Err(e) => {
                    failures.push(format!("[{fixture_name}/{id}] query failed: {e}\n  sql: {sql}"));
                    continue;
                }
            };

            // Check columns
            let want_cols = case["columns"].as_array().unwrap();
            let got_json = res.to_json();
            let got_cols = got_json["columns"].as_array().unwrap();
            if got_cols != want_cols {
                failures.push(format!(
                    "[{fixture_name}/{id}] columns mismatch:\n  got:  {got_cols:?}\n  want: {want_cols:?}"
                ));
                continue;
            }

            // Check rows
            let want_rows = case["rows"].as_array().unwrap();
            let got_rows = got_json["rows"].as_array().unwrap();
            let ordered = case["ordered"].as_bool().unwrap_or(true);

            let rows_match = if ordered {
                got_rows.len() == want_rows.len()
                    && got_rows
                        .iter()
                        .zip(want_rows.iter())
                        .all(|(g, w)| json_cell_eq(g, w))
            } else if got_rows.len() != want_rows.len() {
                false
            } else {
                let mut used = vec![false; want_rows.len()];
                got_rows.iter().all(|g| {
                    if let Some(pos) = want_rows
                        .iter()
                        .enumerate()
                        .position(|(i, w)| !used[i] && json_cell_eq(g, w))
                    {
                        used[pos] = true;
                        true
                    } else {
                        false
                    }
                })
            };

            if !rows_match {
                failures.push(format!(
                    "[{fixture_name}/{id}] rows mismatch (ordered={ordered}):\n  sql:  {sql}\n  got:  {got_rows:?}\n  want: {want_rows:?}"
                ));
            }

            // For crypto-002 (no-password), also verify XQ008 warning was emitted
            if requires == Some("no-password")
                && !res.warnings.iter().any(|w| w.code == "XQ008")
            {
                failures.push(format!(
                    "[{fixture_name}/{id}] expected XQ008 warning, got {:?}",
                    res.warnings
                ));
            }
        }
    }

    assert!(total >= 130, "expected >=130 SQL cases, ran {total}");
    assert!(
        failures.is_empty(),
        "{} of {total} SQL conformance cases failed on '{fixture_name}':\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn sql_conformance_xml() {
    let db = open_dir(
        xod2_root().join("conformance/data/xml"),
        OpenOptions {
            password: None,
            application_key: Some("conformance-property-key"),
            allow_locked_properties: true,
        },
    )
    .unwrap();
    let db_locked = open_dir(
        xod2_root().join("conformance/data/xml"),
        OpenOptions {
            password: None,
            application_key: None,
            allow_locked_properties: true,
        },
    )
    .unwrap();
    run_all_cases_on("xml", &db, Some(&db_locked));
}

#[test]
fn sql_conformance_json() {
    let db = open_dir(
        xod2_root().join("conformance/data/json"),
        OpenOptions {
            password: None,
            application_key: Some("conformance-property-key"),
            allow_locked_properties: true,
        },
    )
    .unwrap();
    run_all_cases_on("json", &db, None);
}

#[test]
fn sql_conformance_binary() {
    let db = open_dir(
        xod2_root().join("conformance/data/binary"),
        OpenOptions {
            password: None,
            application_key: Some("conformance-property-key"),
            allow_locked_properties: true,
        },
    )
    .unwrap();
    run_all_cases_on("binary", &db, None);
}

#[test]
fn sql_conformance_password() {
    let db = open_dir(
        xod2_root().join("conformance/data/password"),
        OpenOptions {
            password: Some("conformance-password"),
            application_key: None,
            allow_locked_properties: true,
        },
    )
    .unwrap();
    run_all_cases_on("password", &db, None);
}
