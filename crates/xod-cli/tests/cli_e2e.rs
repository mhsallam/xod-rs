use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use xod_core::{ColumnSpec, ColumnType, Encoding, EngineOptions, TableSpec, XodEngine};
use xod_fs::FsStorage;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("xod_cli_e2e_{label}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn xod_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_xod"))
}

fn run_xod(args: &[&str]) -> Output {
    xod_cmd().args(args).output().expect("failed to execute xod binary")
}

fn run_xod_with_stdin(args: &[&str], stdin_data: &str) -> Output {
    let mut child = xod_cmd()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn xod binary");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data.as_bytes()).unwrap();
    }
    child.wait_with_output().expect("failed waiting on xod binary")
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_ok(out: &Output, ctx: &str) {
    assert!(
        out.status.success(),
        "{ctx} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
        out.status,
        stdout_str(out),
        stderr_str(out)
    );
}

fn fields(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
        .collect()
}

fn create_sample_db(dir: &Path, encoding: Encoding) {
    let mut eng = XodEngine::open_or_create(
        FsStorage::new(dir).with_sync(true),
        EngineOptions {
            db_name: "shop".to_string(),
            encoding,
            page_size: 16,
            ..Default::default()
        },
    )
    .unwrap();

    eng.register_table(TableSpec {
        table_name: "Shop.Product".to_string(),
        entity_name: "Product".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Name", ColumnType::Text).required(),
            ColumnSpec::new("Category", ColumnType::Text).indexed(),
            ColumnSpec::new("Price", ColumnType::Int).indexed(),
        ],
        cascades: vec![],
    })
    .unwrap();

    for (name, cat, price) in [
        ("Kettle", "kitchen", "45"),
        ("Mug, Ceramic", "kitchen", "15"),
        ("Spade", "garden", "30"),
        ("Trowel", "garden", "20"),
        ("Hose", "garden", "50"),
    ] {
        eng.insert_raw(
            "Product",
            fields(&[
                ("Name", Some(name)),
                ("Category", Some(cat)),
                ("Price", Some(price)),
            ]),
        )
        .unwrap();
    }
}

#[test]
fn stats_on_xml_json_binary_and_xodx_archive() {
    let tmp = TempDir::new("stats");

    for (label, enc, expected_fmt) in [
        ("xml", Encoding::Xml, "xml"),
        ("json", Encoding::Json, "json"),
        ("bin", Encoding::Binary, "binary"),
    ] {
        let dir = tmp.path().join(label);
        create_sample_db(&dir, enc);

        let out = run_xod(&["stats", dir.to_str().unwrap()]);
        assert_ok(&out, &format!("stats on {label}"));
        let v: Value = serde_json::from_str(&stdout_str(&out)).unwrap();
        assert_eq!(v["encoding"], expected_fmt);
        assert_eq!(v["total_rows"], 5);
        assert_eq!(v["tables"].as_object().unwrap().len(), 1);
        assert_eq!(v["tables"]["Shop.Product"]["rows"], 5);
    }

    // Also test stats directly on a packed .xodx archive
    let xml_dir = tmp.path().join("xml");
    let archive = tmp.path().join("shop.xodx");
    let pack_out = run_xod(&["pack", xml_dir.to_str().unwrap(), archive.to_str().unwrap()]);
    assert_ok(&pack_out, "pack for stats");

    let xodx_stats = run_xod(&["stats", archive.to_str().unwrap()]);
    assert_ok(&xodx_stats, "stats on .xodx");
    let v: Value = serde_json::from_str(&stdout_str(&xodx_stats)).unwrap();
    assert_eq!(v["encoding"], "xml");
    assert_eq!(v["total_rows"], 5);
    assert_eq!(v["tables"]["Shop.Product"]["rows"], 5);
}

#[test]
fn query_formats_table_json_csv_with_params_order_by_and_group_by() {
    let tmp = TempDir::new("query");
    let db_dir = tmp.path().join("db");
    create_sample_db(&db_dir, Encoding::Xml);
    let dir_arg = db_dir.to_str().unwrap();

    // 1. --format json with GROUP BY and ORDER BY
    let group_sql = "SELECT Category, COUNT(*) AS cnt, SUM(Price) AS total \
                     FROM Product GROUP BY Category ORDER BY Category ASC";
    let out_json = run_xod(&["query", dir_arg, group_sql, "--format", "json"]);
    assert_ok(&out_json, "query GROUP BY json");
    let j: Value = serde_json::from_str(&stdout_str(&out_json)).unwrap();
    assert_eq!(j["columns"][0]["name"], "Category");
    assert_eq!(j["columns"][1]["name"], "cnt");
    assert_eq!(j["columns"][2]["name"], "total");
    assert_eq!(
        j["rows"],
        serde_json::json!([
            ["garden", 3, 100],
            ["kitchen", 2, 60]
        ])
    );

    // 2. --format table with named parameter (--param) and ORDER BY DESC
    let param_sql = "SELECT Name, Price FROM Product WHERE Category = @cat AND Price >= @min ORDER BY Price DESC";
    let out_table = run_xod(&[
        "query",
        dir_arg,
        param_sql,
        "--format",
        "table",
        "--param",
        "cat=garden",
        "--param",
        "min=30",
    ]);
    assert_ok(&out_table, "query table with named params");
    let table_txt = stdout_str(&out_table);
    let lines: Vec<&str> = table_txt.lines().collect();
    assert_eq!(lines.len(), 4, "expected header + divider + 2 rows:\n{table_txt}");
    assert!(lines[0].contains("Name") && lines[0].contains("Price"));
    assert!(lines[1].contains("-+-"));
    assert!(lines[2].contains("Hose") && lines[2].contains("50"));
    assert!(lines[3].contains("Spade") && lines[3].contains("30"));

    // 3. --format csv with positional parameters (--pos) and comma-escaped field ("Mug, Ceramic")
    let pos_sql = "SELECT Name, Price FROM Product WHERE Category = ? AND Price <= ? ORDER BY Price ASC";
    let out_csv = run_xod(&[
        "query",
        dir_arg,
        pos_sql,
        "--format",
        "csv",
        "--pos",
        "kitchen",
        "--pos",
        "50",
    ]);
    assert_ok(&out_csv, "query csv with positional params");
    assert_eq!(
        stdout_str(&out_csv),
        "Name,Price\n\"Mug, Ceramic\",15\nKettle,45\n"
    );
}

#[test]
fn verify_passes_clean_db_and_detects_tampered_data_and_index() {
    let tmp = TempDir::new("verify");

    // 1. Clean database verifies ok
    let db_dir = tmp.path().join("clean");
    create_sample_db(&db_dir, Encoding::Xml);
    let ok_out = run_xod(&["verify", db_dir.to_str().unwrap()]);
    assert_ok(&ok_out, "verify clean db");
    let ok_json: Value = serde_json::from_str(&stdout_str(&ok_out)).unwrap();
    assert_eq!(ok_json["problems"].as_array().unwrap().len(), 0);

    // 2. Tamper page row data (change indexed Category 'garden' -> 'patio' without updating .xidx)
    let tampered_data_dir = tmp.path().join("tampered_data");
    create_sample_db(&tampered_data_dir, Encoding::Xml);
    let page_file = fs::read_dir(&tampered_data_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("xpag"))
        .expect("expected .xpag file");
    let page_xml = fs::read_to_string(&page_file).unwrap();
    assert!(page_xml.contains("<Category>garden</Category>"));
    fs::write(
        &page_file,
        page_xml.replacen("<Category>garden</Category>", "<Category>patio</Category>", 1),
    )
    .unwrap();

    let bad_data_out = run_xod(&["verify", tampered_data_dir.to_str().unwrap()]);
    assert!(
        !bad_data_out.status.success(),
        "verify must fail on tampered page data"
    );
    let bad_data_json: Value = serde_json::from_str(&stdout_str(&bad_data_out)).unwrap();
    assert!(
        !bad_data_json["problems"].as_array().unwrap().is_empty(),
        "expected non-empty verify problems on tampered page"
    );

    // 3. Tamper .xidx file bytes directly -> verify fails non-zero
    let tampered_idx_dir = tmp.path().join("tampered_idx");
    create_sample_db(&tampered_idx_dir, Encoding::Xml);
    let idx_file = tampered_idx_dir.join("Shop.Product.xidx");
    fs::write(&idx_file, b"CORRUPTED_INDEX_BYTES").unwrap();

    let bad_idx_out = run_xod(&["verify", tampered_idx_dir.to_str().unwrap()]);
    assert!(
        !bad_idx_out.status.success(),
        "verify must fail on corrupted .xidx"
    );
}

#[test]
fn pack_query_stats_on_xodx_and_unpack_roundtrip() {
    let tmp = TempDir::new("pack_unpack");
    let src_dir = tmp.path().join("src");
    let archive = tmp.path().join("bundle.xodx");
    let unpacked_dir = tmp.path().join("unpacked");
    create_sample_db(&src_dir, Encoding::Xml);

    let pack_out = run_xod(&["pack", src_dir.to_str().unwrap(), archive.to_str().unwrap()]);
    assert_ok(&pack_out, "pack");
    assert!(archive.is_file());

    // Stats directly on .xodx
    let stats_out = run_xod(&["stats", archive.to_str().unwrap()]);
    assert_ok(&stats_out, "stats on .xodx");
    let stats_json: Value = serde_json::from_str(&stdout_str(&stats_out)).unwrap();
    assert_eq!(stats_json["total_rows"], 5);
    assert_eq!(stats_json["tables"]["Shop.Product"]["rows"], 5);

    // Query directly on .xodx
    let query_out = run_xod(&[
        "query",
        archive.to_str().unwrap(),
        "SELECT Name FROM Product WHERE Price >= 45 ORDER BY Name",
        "--format",
        "json",
    ]);
    assert_ok(&query_out, "query on .xodx");
    let query_json: Value = serde_json::from_str(&stdout_str(&query_out)).unwrap();
    assert_eq!(query_json["rows"], serde_json::json!([["Hose"], ["Kettle"]]));

    // Unpack to new directory and verify integrity
    let unpack_out = run_xod(&[
        "unpack",
        archive.to_str().unwrap(),
        unpacked_dir.to_str().unwrap(),
    ]);
    assert_ok(&unpack_out, "unpack");

    let verify_out = run_xod(&["verify", unpacked_dir.to_str().unwrap()]);
    assert_ok(&verify_out, "verify unpacked");
    let unpacked_stats = run_xod(&["stats", unpacked_dir.to_str().unwrap()]);
    assert_ok(&unpacked_stats, "stats unpacked");
    let unpacked_json: Value = serde_json::from_str(&stdout_str(&unpacked_stats)).unwrap();
    assert_eq!(unpacked_json["total_rows"], 5);
    assert_eq!(unpacked_json["tables"]["Shop.Product"]["rows"], 5);
}

#[test]
fn convert_roundtrip_json_binary_xml() {
    let tmp = TempDir::new("convert");
    let xml_src = tmp.path().join("src_xml");
    let json_dir = tmp.path().join("out_json");
    let bin_dir = tmp.path().join("out_bin");
    let xml_back = tmp.path().join("out_xml");
    create_sample_db(&xml_src, Encoding::Xml);

    // XML -> JSON
    let out1 = run_xod(&[
        "convert",
        xml_src.to_str().unwrap(),
        json_dir.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_ok(&out1, "convert xml -> json");

    // JSON -> Binary
    let out2 = run_xod(&[
        "convert",
        json_dir.to_str().unwrap(),
        bin_dir.to_str().unwrap(),
        "--format",
        "binary",
    ]);
    assert_ok(&out2, "convert json -> binary");

    // Binary -> XML
    let out3 = run_xod(&[
        "convert",
        bin_dir.to_str().unwrap(),
        xml_back.to_str().unwrap(),
        "--format",
        "xml",
    ]);
    assert_ok(&out3, "convert binary -> xml");

    for (dir, expected_fmt) in [
        (&json_dir, "json"),
        (&bin_dir, "binary"),
        (&xml_back, "xml"),
    ] {
        let stats_out = run_xod(&["stats", dir.to_str().unwrap()]);
        assert_ok(&stats_out, &format!("stats {expected_fmt}"));
        let stats: Value = serde_json::from_str(&stdout_str(&stats_out)).unwrap();
        assert_eq!(stats["encoding"], expected_fmt);
        assert_eq!(stats["total_rows"], 5);
        assert_eq!(stats["tables"]["Shop.Product"]["rows"], 5);

        let verify_out = run_xod(&["verify", dir.to_str().unwrap()]);
        assert_ok(&verify_out, &format!("verify {expected_fmt}"));

        let q_out = run_xod(&[
            "query",
            dir.to_str().unwrap(),
            "SELECT SUM(Price) AS s FROM Product",
            "--format",
            "json",
        ]);
        assert_ok(&q_out, &format!("query {expected_fmt}"));
        let q: Value = serde_json::from_str(&stdout_str(&q_out)).unwrap();
        assert_eq!(q["rows"], serde_json::json!([[160]]));
    }
}

#[test]
fn secure_and_loose_with_password_env_stdin_and_error_handling() {
    let tmp = TempDir::new("secure_loose");
    let db_dir = tmp.path().join("db");
    create_sample_db(&db_dir, Encoding::Xml);
    let dir_arg = db_dir.to_str().unwrap();

    // 1. Secure via --password-env
    let sec_env = xod_cmd()
        .args(["secure", dir_arg, "--password-env", "XOD_CLI_TEST_PW"])
        .env("XOD_CLI_TEST_PW", "s3cr3t-env!")
        .output()
        .unwrap();
    assert_ok(&sec_env, "secure with --password-env");

    // Without password, stats must fail
    let no_pw = run_xod(&["stats", dir_arg]);
    assert!(!no_pw.status.success(), "encrypted DB stats without password must fail");

    // With --password-env, stats succeeds
    let stats_env = xod_cmd()
        .args(["stats", dir_arg, "--password-env", "XOD_CLI_TEST_PW"])
        .env("XOD_CLI_TEST_PW", "s3cr3t-env!")
        .output()
        .unwrap();
    assert_ok(&stats_env, "stats with --password-env");

    // With --password-stdin, query succeeds
    let query_stdin = run_xod_with_stdin(
        &[
            "query",
            dir_arg,
            "SELECT COUNT(*) AS n FROM Product",
            "--format",
            "json",
            "--password-stdin",
        ],
        "s3cr3t-env!\n",
    );
    assert_ok(&query_stdin, "query with --password-stdin");
    let q: Value = serde_json::from_str(&stdout_str(&query_stdin)).unwrap();
    assert_eq!(q["rows"], serde_json::json!([[5]]));

    // 2. Loose via --password-stdin
    let loose_stdin = run_xod_with_stdin(
        &["loose", dir_arg, "--password-stdin"],
        "s3cr3t-env!\r\n",
    );
    assert_ok(&loose_stdin, "loose with --password-stdin");

    // Now stats succeeds without any password
    let plain_stats = run_xod(&["stats", dir_arg]);
    assert_ok(&plain_stats, "stats after loose");

    // 3. Secure via --password-stdin, then loose via --password-env
    let sec_stdin = run_xod_with_stdin(
        &["secure", dir_arg, "--password-stdin"],
        "stdin-pw-42\n",
    );
    assert_ok(&sec_stdin, "secure with --password-stdin");

    let loose_env = xod_cmd()
        .args(["loose", dir_arg, "--password-env", "XOD_CLI_TEST_PW2"])
        .env("XOD_CLI_TEST_PW2", "stdin-pw-42")
        .output()
        .unwrap();
    assert_ok(&loose_env, "loose with --password-env");

    // 4. Missing password flags fail cleanly with non-zero exit
    let missing_secure = run_xod(&["secure", dir_arg]);
    assert!(!missing_secure.status.success(), "secure without password must fail");

    let missing_loose = run_xod(&["loose", dir_arg]);
    assert!(!missing_loose.status.success(), "loose without password must fail");

    let bare_flag = run_xod(&["secure", dir_arg, "--password"]);
    assert!(!bare_flag.status.success(), "bare --password flag must fail");

    let unset_env = xod_cmd()
        .args(["secure", dir_arg, "--password-env", "XOD_CLI_DEFINITELY_UNSET_VAR_999"])
        .env_remove("XOD_CLI_DEFINITELY_UNSET_VAR_999")
        .output()
        .unwrap();
    assert!(!unset_env.status.success(), "unset --password-env must fail");

    let empty_stdin = run_xod_with_stdin(&["secure", dir_arg, "--password-stdin"], "\n");
    assert!(!empty_stdin.status.success(), "empty --password-stdin on secure must fail");

    // 5. Conflicting password flags fail cleanly with non-zero exit
    let conflict_sec_1 = xod_cmd()
        .args([
            "secure",
            dir_arg,
            "--password",
            "pw1",
            "--password-env",
            "XOD_CLI_TEST_PW",
        ])
        .env("XOD_CLI_TEST_PW", "pw2")
        .output()
        .unwrap();
    assert!(
        !conflict_sec_1.status.success(),
        "conflicting --password and --password-env on secure must fail"
    );

    let conflict_sec_2 = run_xod_with_stdin(
        &["secure", dir_arg, "--password", "pw1", "--password-stdin"],
        "pw2\n",
    );
    assert!(
        !conflict_sec_2.status.success(),
        "conflicting --password and --password-stdin on secure must fail"
    );

    let conflict_loose = xod_cmd()
        .args([
            "loose",
            dir_arg,
            "--password-env",
            "XOD_CLI_TEST_PW",
            "--password-stdin",
        ])
        .env("XOD_CLI_TEST_PW", "pw1")
        .stdin(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        !conflict_loose.status.success(),
        "conflicting --password-env and --password-stdin on loose must fail"
    );

    let conflict_stats = xod_cmd()
        .args([
            "stats",
            dir_arg,
            "--password",
            "pw1",
            "--password-env",
            "XOD_CLI_TEST_PW",
        ])
        .env("XOD_CLI_TEST_PW", "pw2")
        .output()
        .unwrap();
    assert!(
        !conflict_stats.status.success(),
        "conflicting --password and --password-env on stats must fail"
    );

    let conflict_stats_stdin = run_xod_with_stdin(
        &["stats", dir_arg, "--password", "pw1", "--password-stdin"],
        "pw2\n",
    );
    assert!(
        !conflict_stats_stdin.status.success(),
        "conflicting --password and --password-stdin on stats must fail"
    );
}
