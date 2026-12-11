use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use xod_core::{parse_column_types_json, DatabaseColumnTypes, OpenOptions};
use xod_fs::open_dir;

fn xod2_root() -> PathBuf {
    // Workspace root is E:\...\xod\xod-rs; sibling repo is ../xod2.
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

fn load_column_types(section: &str) -> DatabaseColumnTypes {
    let path = xod2_root().join("conformance/format/column-types.json");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let json: Value = serde_json::from_str(&raw).unwrap();
    parse_column_types_json(&json[section])
}

fn load_expected_content(file: &str) -> Value {
    let path = xod2_root().join("conformance/format").join(file);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap()
}

fn assert_fixture(
    name: &str,
    dir: &Path,
    password: Option<&str>,
    app_key: Option<&str>,
    types_section: &str,
    expected_file: &str,
    expected_secrets: Option<&[&str]>,
) {
    let col_types = load_column_types(types_section);
    let db = open_dir(
        dir,
        OpenOptions {
            password,
            application_key: app_key,
            allow_locked_properties: false,
        },
    )
    .unwrap_or_else(|e| panic!("fixture '{name}' failed to open: {e}"));

    if let Some(want_secrets) = expected_secrets {
        let want: Vec<String> = want_secrets.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            db.secrets, want,
            "fixture '{name}': decrypted AES256 secrets mismatch"
        );
    }

    let got_content = db.to_conformance_json(Some(&col_types));
    let expected_content = load_expected_content(expected_file);
    assert_eq!(
        got_content, expected_content,
        "fixture '{name}': decoded content differs from {expected_file}"
    );

    let report = db.verify_indexes(Some(&col_types));
    assert!(
        report.is_ok(),
        "fixture '{name}': index verification failed: {:?}",
        report.problems
    );
    assert!(
        report.index_entries > 0,
        "fixture '{name}': expected at least one index entry"
    );
}

const DATASET_SECRETS: &[&str] = &["sk-billing-0001", "sk-mail-0002"];
const DATASET_KEY: &str = "conformance-property-key";

#[test]
fn conformance_xml_fixture() {
    assert_fixture(
        "xml",
        &xod2_root().join("conformance/data/xml"),
        None,
        Some(DATASET_KEY),
        "dataset",
        "content.json",
        Some(DATASET_SECRETS),
    );
}

#[test]
fn conformance_json_fixture() {
    assert_fixture(
        "json",
        &xod2_root().join("conformance/data/json"),
        None,
        Some(DATASET_KEY),
        "dataset",
        "content.json",
        Some(DATASET_SECRETS),
    );
}

#[test]
fn conformance_binary_fixture() {
    assert_fixture(
        "binary",
        &xod2_root().join("conformance/data/binary"),
        None,
        Some(DATASET_KEY),
        "dataset",
        "content.json",
        Some(DATASET_SECRETS),
    );
}

#[test]
fn conformance_password_fixture() {
    assert_fixture(
        "password",
        &xod2_root().join("conformance/data/password"),
        Some("conformance-password"),
        None,
        "dataset",
        "content.json",
        Some(DATASET_SECRETS),
    );
}

#[test]
fn conformance_password_wrong_password_fails() {
    let res = open_dir(
        xod2_root().join("conformance/data/password"),
        OpenOptions {
            password: Some("wrong-password"),
            application_key: None,
            allow_locked_properties: false,
        },
    );
    assert!(res.is_err(), "wrong password must fail decryption");
}

#[test]
fn conformance_stored_values_fixture() {
    assert_fixture(
        "stored-values",
        &xod2_root().join("conformance/data/stored-values"),
        None,
        None,
        "stored-values",
        "content-stored-values.json",
        None,
    );
}

#[test]
fn conformance_v1_2_5_fixture() {
    assert_fixture(
        "v1.2.5",
        &xod2_root().join("tests/Xod.Tests/fixtures/v1.2.5-xml"),
        None,
        None,
        "v1.2.5",
        "content-v1.2.5.json",
        None,
    );
}

#[test]
fn xodx_archive_roundtrip_matches_conformance() {
    use xod_core::{pack_xodx, Database, ZipStorage};
    use xod_fs::FsStorage;

    let src = FsStorage::new(xod2_root().join("conformance/data/xml"));
    let packed = pack_xodx(&src).expect("pack_xodx should succeed");
    assert!(packed.len() > 100);

    let zip_storage = ZipStorage::from_bytes(&packed).expect("ZipStorage::from_bytes should succeed");
    let db = Database::open(
        &zip_storage,
        OpenOptions {
            password: None,
            application_key: Some(DATASET_KEY),
            allow_locked_properties: false,
        },
    )
    .expect("Database::open from .xodx should succeed");

    let col_types = load_column_types("dataset");
    assert_eq!(
        db.to_conformance_json(Some(&col_types)),
        load_expected_content("content.json")
    );
    let report = db.verify_indexes(Some(&col_types));
    assert!(report.is_ok(), "index verification failed: {:?}", report.problems);
}
